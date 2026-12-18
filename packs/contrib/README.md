# Contributing a memory pack

Community packs live here, one folder per pack:

```
packs/contrib/<pack-name>/
  pack.json        manifest
  documents.jsonl  one document per line
  README.md        what it is, credit, how to use it
```

The easiest way to make one is to export it from a real project or session:

```sh
membrick export pack <pack-name> --session <id> \
  --description "What this memory is for" \
  --author "Your name" \
  --source "Where the knowledge came from, with links" \
  --license "Terms for reuse" \
  --tags "topic,area"
```

## Requirements

- **Manifest complete**: name, description, author, source, license,
  version, and tags filled in honestly. `document_count` must match
  `documents.jsonl`.
- **Credit and license**: if the knowledge comes from someone else's work
  (a tutorial, docs, a book), the source must be credited with links in
  both the manifest and the README, and the license field must state the
  terms. Paraphrase in your own words; never republish copyrighted text,
  transcripts, or documentation verbatim.
- **README**: what the pack teaches your agent, how to import it
  (`membrick import pack packs/contrib/<pack-name>`), an example prompt,
  and honest limits (manual steps, prerequisites, what is not covered).
- **Naming**: lowercase kebab-case, descriptive, no trademark confusion
  (`blender-christmas-tree`, not `pack1` or `official-blender`).
- **Data only**: packs are documents. No scripts, no binaries, nothing
  that executes on import.

## Review

Open a pull request adding your folder. Review checks: manifest and README
complete, credit and license in order, pack imports cleanly into a fresh
project, and search over the imported pack returns sensible results for the
prompts in your README. Packs that prove broadly useful may be promoted to
`packs/releases/` with the author's agreement.
