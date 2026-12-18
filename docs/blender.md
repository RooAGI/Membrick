# Blender projects

Membrick gives an agent working in Blender a memory of the project: every
asset in the file, how the assets relate, and what the render settings
are. It never reads the `.blend` binary. Instead, a small script inside
Blender writes a JSON scene dump next to the file, and Membrick indexes
the dump.

## Produce the scene dump

`scripts/blender_dump.py` writes `scene.blend.json` next to `scene.blend`.
Run it either way:

```sh
# Headless, for one file
blender --background scene.blend --python scripts/blender_dump.py
```

Or inside Blender: open the Scripting workspace, open the script, and run
it. It dumps once immediately and then re-dumps on every save for the rest
of the session. Every `bpy` access in the script is guarded, so one odd
data-block or an attribute renamed between Blender versions cannot kill
the dump.

## How indexing picks it up

Point Membrick at the project folder as usual. Every `.blend` file with a
dump next to it becomes one document per data-block:

- `christmas.blend#object/Tree`, `christmas.blend#material/OrnamentRed`,
  `christmas.blend#image/hdri.exr`, `christmas.blend#action/Wave`, and so
  on for every kind in the coverage table below.
- `group_id` is the `.blend` file, so results group by file.
- Filters: `type` (the data-block kind), `blend_file`, `collection` where
  one applies, `catalog` for Asset Browser assets, and `library` for
  linked data-blocks.
- Links run from a data-block to the data-blocks it uses: object to
  materials, collections, parent, its data block, action, and particle
  systems; material and world to their images and nested node groups;
  action to the objects using it; particle system and simulation to their
  host object; any linked data-block to its library; any asset to its
  catalog. Library and catalog documents link back to their members.
- The document timestamp is the dump time, so the latest dump is what is
  current. Deleted data-blocks disappear on the next scan.

A `.blend` without a dump is skipped, and a malformed dump skips only its
own file. The workspace watcher reindexes when either the `.blend` file or
its dump changes.

Lights and cameras get their own documents (`#light/…`, `#camera/…`)
beside the object document, because the light or camera data-block is the
reusable asset and can be shared by several objects. The object document
links to it.

## Asset coverage

| Kind (`type` filter) | What is captured |
| --- | --- |
| `scene` | World, active camera, frame range, sequencer strips, render settings (engine, resolution, fps, samples) |
| `view_layer` | Scene, enabled and excluded collections, active object |
| `world` | Color, node summary, environment texture (HDRI) link |
| `compositor` | Node summary for the active scene's compositor tree |
| `object` | Type, data block link, collections, materials, modifiers (with geometry-node group links), constraints, vertex groups, shape keys, particle systems, action, parent, location, dimensions, custom property names |
| `mesh` | Vertex, edge, and polygon counts, materials, shape keys, UV maps, attributes |
| `curve` | Curve, font, and surface data: splines, points, text body, materials, shape keys, bevel, extrude |
| `metaball` | Element count, resolution, materials |
| `armature` | Bone names and count, pose position, objects using the rig |
| `action` | Frame range, F-curve count (legacy and layered actions), pose markers, objects using it, pose-asset flag |
| `material` | Base color, metallic, roughness, node summary, images and nested node groups used, objects using it |
| `collection` | Parent, child collections, objects |
| `node_group` | Shader, geometry, compositor, and texture groups: inputs, outputs, node summary |
| `image` | Filepath, color space, pixel size, packed or external, source, alpha mode, materials and worlds using it |
| `texture` | Type, image link, node summary for node textures |
| `particle_system` | Type, count, emit source, physics, hair length, render type, host objects |
| `simulation` | Cloth, fluid, soft body, rigid body, dynamic paint, ocean, and explode modifiers, plus the scene rigid body world: host object and settings summary |
| `light` | Type, energy, color, shape, size, objects using it |
| `camera` | Type, focal length, sensor width, clip range, objects using it |
| `brush` | Mode, size, strength, texture link |
| `font` | Filepath, packed or external |
| `sound` | Filepath, packed or external, duration |
| `movie_clip` | Filepath, pixel size, frame duration, source |
| `cache_file` | Alembic and USD caches: filepath, scale, sequence flag |
| `text_block` | Line count and first line |
| `library` | Linked library filepath and the data-blocks linked from it |
| `catalog` | Asset Browser catalog path and the assets in it (derived) |
| `lattice`, `volume`, `grease_pencil`, `point_cloud`, `speaker`, `light_probe`, `mask`, `palette`, `paint_curve`, `shape_key`, `line_style`, `workspace`, `screen` | Summary per data-block via the generic `data_blocks` catch-all; speakers link to their sound |

Every data-block may also carry linked-library origin (`library`,
`library_filepath`) and Asset Browser metadata (`catalog_path`,
`catalog_uuid`, `asset_tags`, `asset_description`). Catalog paths are
resolved best-effort from `blender_assets.cats.txt` files in the user's
asset libraries; when a path cannot be resolved, the catalog UUID is
still recorded.

Node-bearing assets (materials, worlds, node groups, compositor,
textures) carry a node summary: counts by node type, named nodes with
labels, and the images and nested node groups the tree uses.

## Dump schema

`membrick-blender-dump/1`. The version stays `/1` because growth is
additive: every field is optional and unknown fields are ignored, so a
dump from the first producer still ingests, and an agent or another tool
can write dumps too. Top-level arrays are named after the kinds above
(`objects`, `materials`, `images`, `actions`, …), plus `compositor` and
the generic `data_blocks` array whose entries state their `kind`
explicitly. The legacy top-level `scene` + `render` pair is still
accepted when `scenes` is absent. The full shape is documented at the
top of `src/adapters/blender.rs`.
