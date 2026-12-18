# Blender projects

Membrick gives an agent working in Blender a memory of the project: what
objects, materials, and collections exist, how they relate, and what the
render settings are. It never reads the `.blend` binary. Instead, a small
script inside Blender writes a JSON scene dump next to the file, and
Membrick indexes the dump.

## Produce the scene dump

`scripts/blender_dump.py` writes `scene.blend.json` next to `scene.blend`.
Run it either way:

```sh
# Headless, for one file
blender --background scene.blend --python scripts/blender_dump.py
```

Or inside Blender: open the Scripting workspace, open the script, and run
it. It dumps once immediately and then re-dumps on every save for the rest
of the session.

## How indexing picks it up

Point Membrick at the project folder as usual. Every `.blend` file with a
dump next to it becomes one document per data-block:

- `christmas.blend#object/Tree`, `christmas.blend#material/OrnamentRed`,
  `christmas.blend#collection/Holiday`, `christmas.blend#node_group/SnowScatter`,
  and `christmas.blend#scene/Christmas` for the render settings.
- `group_id` is the `.blend` file, so results group by file.
- Filters: `type` (`object`, `material`, `collection`, `node_group`,
  `scene`), `blend_file`, and `collection` where one applies.
- Links run from an object to its materials, collections, and parent, and
  from a collection to its parent.
- The document timestamp is the dump time, so the latest dump is what is
  current. Deleted objects disappear on the next scan.

A `.blend` without a dump is skipped, and a malformed dump skips only its
own file. The workspace watcher reindexes when either the `.blend` file or
its dump changes.

## Dump schema

`membrick-blender-dump/1`. Every field is optional and unknown fields are
ignored, so an agent or another tool can write dumps too, and the schema can
grow without breaking older dumps. The full shape is documented at the top
of `src/adapters/blender.rs`.
