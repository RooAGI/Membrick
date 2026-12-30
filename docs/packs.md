# Memory packs

A memory pack is a shareable bundle of Membrick documents: a directory
with two files that anyone can import and start using.

```text
christmas-steps/
  pack.json          manifest: name, description, author, source, license
  documents.jsonl    one source document per line
```

Packs carry documents, not index files. Documents are portable across
machines and Membrick versions, reviewable in a pull request, and
re-index cleanly on import. A shared repository of packs works like a
package registry for memory: publish a folder, and other people import
it into their project and search it immediately.

## Export

From the command line:

```sh
# A recorded session, the shareable form of `record_session` capture
membrick export pack christmas-steps . --session <session-id> --provider claude

# One group, or the whole memory store
membrick export pack blender-assets . --group pack:other
membrick export pack project-memory .

# Manifest fields
membrick export pack christmas-steps . --session <session-id> \
  --description "Christmas tree tutorial steps" \
  --author "Your Name" \
  --source "https://example.com/tutorial" \
  --license "CC-BY-4.0" \
  --tags blender,christmas \
  --output packs/christmas-steps
```

The default output is `<PATH>/.membrick/packs/<NAME>`. Export refuses to
replace an existing pack unless `--overwrite` is given, and refuses an
empty scope.

From an agent, the `export_pack` MCP tool does the same thing. Its
default scope is the current session, resolved the same way
`add_memory` resolves it, so "save what we just figured out as a pack"
exports the recorded session. Pass `scope: "group"` with `group_id`, or
`scope: "all"`, for the other scopes. Session documents are the ones
whose `group_id` carries the session id, as recorded by
`record_session` capture and `add_memory`.

A session pack sits next to the existing recorded-session commands:
`membrick session promote` and `membrick session replay` work with a
recorded session locally, and a session pack makes that same session
importable somewhere else.

## Harbor export

The pack is Membrick's native format. The same export also writes a
[Harbor](https://docs.harborframework.com/tasks/overview) task, so a
pack can be run and measured as an agent task:

```sh
membrick export pack blender-christmas-tree . --session <session-id> \
  --format harbor --output tasks/blender-christmas-tree
```

The `export_pack` MCP tool takes the same `format: "harbor"` argument
(plus `org` for the Harbor package name, default `membrick`, so the
task is `membrick/<pack-name>`). The task directory is self-contained:

```text
blender-christmas-tree/
  task.toml            schema 1.4, [task] from the pack manifest
  environment/
    Dockerfile         installs Membrick, imports the pack at build time
    pack/              the embedded pack (pack.json, documents.jsonl)
  steps/part-1/        one Harbor step per `part` filter value
    instruction.md     that part's step documents, in seq order
    tests/test.sh      verifier, writes /logs/verifier/reward.txt
    solution/README.md reference-solution placeholder
  steps/part-2/ ...
  tests/test.sh        base verifier fallback
```

Documents grouped by a `part` filter become Harbor
[multi-step](https://docs.harborframework.com/tasks/multi-step) steps;
packs without parts export as a single-step task with a root
`instruction.md`, `tests/`, and `solution/`. The environment declares
Membrick as a stdio MCP server in `task.toml`, so compatible agents
start with the pack already in memory. Packs tagged `blender` also get
Blender installed in the image; other packs get a plain Python image.

The generated verifier is generic: it checks that the agent recorded
progress in Membrick memory. Task authors add domain checks (expected
files, scene state, values from the pack documents) to `tests/test.sh`
before publishing the task.

## Skill export

The same export also writes an [Agent Skill](https://agentskills.io/specification),
so the knowledge works in any agent that loads skills, with or without
Membrick:

```sh
membrick export pack christmas-steps . --session <session-id> --format skill \
  --description "Build a Christmas tree in Blender. Use when modeling a tree, ornaments or lights." \
  --output .claude/skills/christmas-steps
```

```text
christmas-steps/
  SKILL.md              name, description, how to use it, list of references
  references/
    01-part-1.md        the documents of one part or chapter, in order
    02-part-2.md
```

The default output is `<PATH>/.membrick/skills/<NAME>`. The `export_pack` MCP
tool takes `format: "skill"`.

- **Description:** required. Agents read it to decide when to load the skill,
  so say what it covers and when to use it, in at most 1024 characters.
- **Name:** lowercase letters, digits and single hyphens, at most 64
  characters. The output folder must have the same name.
- **References:** documents are grouped by their `part` or `chapter` filter, or
  by their second heading. Groups over about 40 KB are split, so an agent
  reads only what it needs.
- **Sources:** public web addresses are kept. Addresses of local sessions are
  left out.
- **Overwrite:** `--overwrite` replaces `SKILL.md` and the generated reference
  files, and keeps files you added.

To turn a pack you already have into a skill, import it and export its group:

```sh
membrick import pack packs/christmas-steps .
membrick export pack christmas-steps . --group pack:christmas-steps --format skill \
  --description "..."
```

Use a pack when the knowledge should be searched together with project memory,
and when people should get updates by importing it again. Use a skill when it
should work without Membrick. A skill cannot be imported back as a pack.

## Import

```sh
membrick import pack packs/christmas-steps .
```

Or the `import_pack` MCP tool with a `path`, so an agent can load shared
memory mid-session. Imported documents are searchable immediately.

Import semantics:

- Document ids are namespaced by pack name: `pack:<name>:<doc_id>`.
  Two packs, or a pack and local memory, cannot collide.
- Imported documents group under `pack:<name>`. The origin group and
  session are kept as `origin_group_id` and `origin_session_id`
  filters, with `pack_name`, `pack_version`, and `origin_provider`
  provenance. The importing workspace does not pretend it recorded
  that session.
- Links and supersession that point inside the pack follow the
  namespacing. A `supersedes_id` pointing outside the pack is dropped,
  so an import can never retire local memory by accident.
- Re-importing the same pack replaces its previous documents. The
  report counts added, updated, and removed documents, so importing a
  newer version updates in place instead of duplicating.
- Internal filters from the exporting store (`memory_user_id`,
  `request_id`, `request_fingerprint`, `expires_at_ms`) are stripped
  on export and ignored on import.

## Ordering

Order is structural, in three places:

- **In the file.** Export writes `documents.jsonl` in sequence order,
  deterministically, so a pack diffs like a table of contents instead
  of a hash shuffle.
- **In each document.** A document's position is the reserved `seq`
  filter, a plain integer stored in the existing filters map (the same
  pattern as `timestamp_kind`, so persisted records stay compatible
  and no schema change is needed). Because it is a filter, it is
  queryable: search with `filters: {"seq": "1"}` addresses the first
  step exactly, instead of hoping ranking finds it. Prev/next
  navigation uses the document `links` field, which import namespaces
  like every other in-pack link.
- **In the manifest.** `sequence` lists the doc_ids in order. Import
  validates the documents against it and restores that order; a
  mismatch is reported, never silently repaired, because order is
  content. Packs written before ordering existed have no `sequence`
  and import in file order.

Writers set order at write time. The `add_memory` MCP tool takes
optional `seq`, `links`, and `filters` arguments (the Python SDK
`add` takes the same keyword arguments), so a tutorial bridge writes
step 37 with `seq: 37`, links to steps 36 and 38, and filters like
`{"part": "2", "executable": "mcp"}`. Plain `filters` are stored
as-is for exact search matching; they are not `mem0-json:`-encoded
metadata. Reserved keys (store internals and pack provenance such as
`pack_name`) cannot be set this way.

Export preserves existing `seq` values. Documents without one are
assigned a `seq` in the exported pack, continuing after the highest
existing value (or from 1), in recorded order: timestamp first, doc_id
as the stable tie-break. The store itself is not modified. A session
recorded before writers set `seq` therefore still exports as an
ordered, addressable pack, with the caveat that untimestamped
documents order by doc_id among themselves.

## Pack format

`pack.json` fields:

| Field | Meaning |
|---|---|
| `format` | Always `membrick-pack/1` |
| `name` | Pack name: letters, digits, `-`, `_`, `.` |
| `description` | What the pack contains |
| `author` | Who made it |
| `source` | Where the knowledge came from; credit travels with the pack |
| `license` | License for the pack contents |
| `version` | Pack version, default `1.0.0` |
| `created_at` | Export time, RFC 3339 |
| `document_count` | Number of lines in `documents.jsonl` |
| `sequence` | Ordered doc_ids, the pack's table of contents |
| `tags` | Free-form tags |
| `scope` | Export scope: `all`, `group:<id>`, or `session:<id>` |
| `origin_session_id` | For session packs, the recorded session id |
| `origin_provider` | Provider that recorded the session, when known |
| `recorded_from` / `recorded_to` | Earliest and latest document timestamps |

`documents.jsonl` holds one source document per line with `doc_id`,
`source`, `content`, `concept`, `group_id`, `headings`, `links`,
`timestamp`, `author_agent`, `filters`, and `key_phrases` when present.
Hand-authored packs only need the same shape; export is not required to
produce one.

Packs are data only. Import validates the manifest and every document,
caps document count and sizes, rejects duplicate ids and pack files
that resolve outside the pack directory, and never executes anything
from the pack.

## Publishing a pack

Put the pack directory in a repository, one folder per pack, and open a
pull request. Before publishing:

- Fill in `description`, `author`, `source`, and `license`. If the
  knowledge came from someone else's tutorial, article, or project,
  credit them in `source` and respect their license. Paraphrase steps
  in your own words rather than republishing transcripts.
- Read `documents.jsonl` once. A session export contains what was
  recorded in that session, which can include local paths, names, or
  half-finished thoughts you may not want to share.
- Bump `version` when the contents change. Importers re-importing the
  pack get the update in place.
