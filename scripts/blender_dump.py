# Membrick scene dump for Blender.
#
# Writes a JSON sidecar next to the open .blend file (scene.blend ->
# scene.blend.json) describing the scene's objects, materials, collections,
# node groups, and render settings. Membrick indexes the sidecar, never the
# .blend binary, so an agent working in Blender can search and recall what
# is in the project.
#
# Run it any of these ways:
#
#   Headless, for one file:
#     blender --background scene.blend --python scripts/blender_dump.py
#
#   Inside Blender: open the Scripting workspace, open this file, Run Script.
#   It dumps once immediately and then re-dumps on every save for the rest
#   of the session.
#
# The dump schema is "membrick-blender-dump/1", documented in
# src/adapters/blender.rs and docs/blender.md. Every field is optional on
# the reading side, so this script may grow new fields safely.

import json
import os
from datetime import datetime, timezone

import bpy
from bpy.app.handlers import persistent


def _vec(values):
    return [round(float(v), 4) for v in values]


def _material_summary(material):
    entry = {"name": material.name, "use_nodes": bool(material.use_nodes)}
    entry["base_color"] = _vec(material.diffuse_color)
    if material.use_nodes and material.node_tree:
        for node in material.node_tree.nodes:
            if node.type == "BSDF_PRINCIPLED":
                base = node.inputs.get("Base Color")
                if base is not None:
                    entry["base_color"] = _vec(base.default_value)
                metallic = node.inputs.get("Metallic")
                if metallic is not None:
                    entry["metallic"] = round(float(metallic.default_value), 4)
                roughness = node.inputs.get("Roughness")
                if roughness is not None:
                    entry["roughness"] = round(float(roughness.default_value), 4)
                break
    return entry


def _render_summary(scene):
    render = scene.render
    entry = {
        "engine": render.engine,
        "resolution": [render.resolution_x, render.resolution_y],
        "fps": round(render.fps / render.fps_base, 3) if render.fps_base else render.fps,
    }
    cycles = getattr(scene, "cycles", None)
    if cycles is not None and hasattr(cycles, "samples"):
        entry["samples"] = int(cycles.samples)
    else:
        eevee = getattr(scene, "eevee", None)
        if eevee is not None and hasattr(eevee, "taa_render_samples"):
            entry["samples"] = int(eevee.taa_render_samples)
    return entry


def build_dump():
    scene = bpy.context.scene
    objects = []
    for obj in scene.objects:
        objects.append(
            {
                "name": obj.name,
                "type": obj.type,
                "collections": [c.name for c in obj.users_collection],
                "materials": [
                    slot.material.name
                    for slot in obj.material_slots
                    if slot.material is not None
                ],
                "modifiers": [mod.name for mod in obj.modifiers],
                "parent": obj.parent.name if obj.parent else None,
                "location": _vec(obj.location),
                "dimensions": _vec(obj.dimensions),
            }
        )

    # Parent of each collection, from the scene collection tree.
    parents = {}

    def walk(collection, parent_name):
        for child in collection.children:
            parents[child.name] = parent_name
            walk(child, child.name)

    walk(scene.collection, None)
    collections = [
        {
            "name": collection.name,
            "parent": parents.get(collection.name),
            "objects": [obj.name for obj in collection.objects],
        }
        for collection in bpy.data.collections
    ]

    return {
        "schema": "membrick-blender-dump/1",
        "scene": scene.name,
        "dumped_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "blend_file": os.path.basename(bpy.data.filepath),
        "objects": objects,
        "materials": [_material_summary(m) for m in bpy.data.materials],
        "collections": collections,
        "node_groups": [
            {"name": group.name, "type": getattr(group, "type", group.bl_idname)}
            for group in bpy.data.node_groups
        ],
        "render": _render_summary(scene),
    }


def write_dump():
    filepath = bpy.data.filepath
    if not filepath:
        print("membrick: save the .blend file first, then run the dump again")
        return None
    sidecar = filepath + ".json"
    with open(sidecar, "w", encoding="utf-8") as handle:
        json.dump(build_dump(), handle, indent=2, ensure_ascii=False)
        handle.write("\n")
    print("membrick: wrote scene dump to %s" % sidecar)
    return sidecar


@persistent
def _dump_on_save(_filepath):
    write_dump()


def register_save_handler():
    handlers = bpy.app.handlers.save_post
    if _dump_on_save not in handlers:
        handlers.append(_dump_on_save)


if __name__ == "__main__":
    write_dump()
    # In a GUI session, keep the dump fresh on every save. In background
    # mode there is no later save, so this is a no-op there.
    if not bpy.app.background:
        register_save_handler()
