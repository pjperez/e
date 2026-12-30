# Examples

Working starting points for each extension surface. Copy a folder, edit it,
reload (Settings → Extensions → **Reload extensions**, or `/reload`).

| example | copy to | what it shows |
|---------|---------|---------------|
| `plugins/hello/` | `~/.e/plugins/hello/` | a tool, a `/hi` command, an event listener |
| `plugins/git-guard/` | `~/.e/plugins/git-guard/` | blocking a tool call before it runs |
| `plugins/terminal/` | `~/.e/plugins/terminal/` | a side-pane view driving a real shell over `pty` |
| `plugins/files/` | `~/.e/plugins/files/` | a side-pane view browsing the project over `fs` |
| `skills/commit-style/` | `~/.e/skills/commit-style/` | a SKILL.md the model loads on demand |
| `mcp.json` | `~/.e/mcp.json` | MCP servers, env vars, and one parked server |

`terminal` and `files` contribute tabs to the side pane (⧉ in the top bar, or
`Ctrl`/`Cmd` `B`). Between them they use every pane capability: `views` for the
tab itself, `pty` for a live shell, `fs` for read-only browsing. Both are bound
to the chat they were opened in, so a terminal keeps running in that project's
folder while you read another conversation.

The terminal is also the honest measure of what a view can be: `pty` hands it a
byte stream and a size, and the ~700 lines in `plugins/terminal/index.js` are
the VT parser and grid renderer that turn those bytes into a screen. Nothing
about it is privileged — a plugin you write has the same API.

Ordinary user extensions (`~/.e/…`) can also live in a project (`<project>/.e/…`),
where it applies to that project only and shadows a global one of the same
name. The full reference is [docs/EXTENDING.md](../docs/EXTENDING.md).

## Included operations

No folders to copy. In desktop Codemode, search first and use the returned
handle in the same script. This example asks for approval before sending
public search terms to Learn:

```js
const matches = JSON.parse(await tools.e_find_tools({ query: "learn_search" }));
const search = matches.find(m => m.name === "learn_search");
if (!search) throw new Error("Learn is unavailable in this chat.");
text(await tools.e_call_tool({
  handle: search.handle,
  arguments: { query: "Windows Web Account Manager", limit: 2 }
}));
```

For a private read, use a separately approved project and ask the agent to
find `ado_build_failure` with `{"build_id":417}`. The number is synthetic.
The binding supplies the organization, project and repository, not the
agent. The operation does not queue a build or post comments.
