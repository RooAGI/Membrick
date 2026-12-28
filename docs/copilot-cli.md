# Use Membrick with GitHub Copilot CLI

Connect Membrick to a project so GitHub Copilot CLI can find earlier decisions
and save useful outcomes as work continues. Project memory is stored in
`.membrick/memory/` and can be shared with other connected agents.

This page is about the `copilot` command in the terminal. Copilot in an editor
and the Copilot cloud agent are not covered.

## 1. Install Membrick

On macOS or Linux, download and verify the official release with:

```bash
curl -fsSL https://raw.githubusercontent.com/RooAGI/Membrick/main/scripts/install.sh | sh
```

On Windows, download `membrick-windows-x86_64.exe` from the
[release page](https://github.com/RooAGI/Membrick/releases/latest).

## 2. Enable Membrick for this project

Open a terminal in the project folder and run:

```bash
membrick install copilot .
```

Restart Copilot CLI if it was already open. The command writes:

| Where | What |
|---|---|
| `~/.copilot/mcp-config.json` | One `membrick` server entry. Your other servers are kept. |
| `~/.copilot/hooks/membrick.json` | The Membrick hooks, in a file of their own. |
| `AGENTS.md` in the project | A marked block that tells the agent to use memory. The rest of the file is kept. |
| `.agents/skills/membrick-memory/` in the project | The memory skill. A file with different text is kept; add `--force-skill` to replace it. |

If you set `COPILOT_HOME`, that folder is used instead of `~/.copilot`.

The server entry and the hooks are shared by all your projects. Both find the
project from the folder Copilot runs in, so you can use several projects side
by side. In a folder without Membrick the hooks do nothing, and the server
offers only the tools that list, install and remove projects.

### What the hooks do

- **When a session starts**, Copilot is reminded of earlier decisions and open
  work.
- **When you send a request**, matching memories are added to the text the
  model gets. Your own message stays as you wrote it.
- **When Copilot starts a subagent**, memories that match its task are added to
  the task.
- **When a turn ends**, and before a long conversation is shortened, what was
  added to the session log since the last capture is saved: your request, the
  reply, the tool calls, and the start and end of long tool output. The work of
  each subagent is saved as a memory of its own. Credentials are removed.
- **When the session ends**, anything left is saved.

The hooks only hand over the work. The resident server saves it and tries again
if that fails.

Copilot can start the end-of-turn hook just before it writes the final reply to
its log. The hook waits for the reply, for half a second at most. A reply that
comes later is saved by the resident server.

Membrick reads session logs only from the project and from Copilot's own
`session-state` folder. It does not install a `preToolUse` hook, because Copilot
blocks a tool when that hook fails.

## 3. Try it

Ask Copilot to look up a decision from earlier work, or continue work in a new
session.

## 4. If memory is not available

Restart Copilot CLI and make sure you opened a project where Membrick is
installed. You can check the MCP connection with:

```bash
membrick verify copilot .
```

## 5. Remove Membrick from a project

```bash
membrick uninstall copilot .
```

This removes the project's `copilot` registration. The block in `AGENTS.md` and
the memory skill are removed too, unless another installed agent uses them or
you edited the skill. The shared server entry and hooks are removed with the
last Copilot project. Until then, the hooks keep working in every folder that
still has `.membrick` data. Project memory in `.membrick/` and the Membrick
executable are kept.

For details, see [all agent integrations](agents.md) and
[session recording](session-recording-design.md).
