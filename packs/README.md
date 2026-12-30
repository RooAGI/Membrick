# Memory packs

A memory pack is a shareable bundle of Membrick documents: a `pack.json`
manifest plus `documents.jsonl`, one document per line. Import a pack into
your project and your agent starts with that memory already searchable,
instead of an empty store.

```sh
membrick import pack packs/releases/blender-christmas-tree
```

Re-importing the same pack updates it in place instead of duplicating
documents. Imported documents carry provenance, so search can say which pack
a memory came from. Packs are data only; importing one never executes code.

## Two tiers

- **`releases/`** — official packs, built and maintained by RooAGI.
- **`contrib/`** — community packs. See [contrib/README.md](contrib/README.md)
  for how to contribute one.

## Official packs

| Pack | What it is |
|---|---|
| [blender-christmas-tree](releases/blender-christmas-tree/) | 129 step documents for building a Christmas tree in Blender, following Ryan King Art's tutorial series. Your agent can follow the build step by step, track progress, and resume across sessions. |

## Making your own pack

Export any session, group, or your whole store:

```sh
membrick export pack my-pack                  # whole store
membrick export pack my-pack --session <id>   # one recorded session
membrick export pack my-pack --group <id>     # one group
```

A recorded session exported as a pack is the shareable form of that session:
someone else imports it and their agent starts where yours left off. Agents
can also do this mid-session through the `export_pack` and `import_pack`
MCP tools.

Add `--format skill --description "..."` to write an Agent Skill instead, for
agents that do not use Membrick.

Full format and semantics are documented in `docs/packs.md`.
