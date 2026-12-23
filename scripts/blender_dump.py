# Membrick scene dump for Blender.
#
# Writes a JSON sidecar next to the open .blend file (scene.blend ->
# scene.blend.json) describing every asset in the file: scenes, view
# layers, worlds, compositor, objects, meshes, curves, metaballs,
# armatures, actions, materials, collections, node groups, images,
# textures, particle systems, simulations, lights, cameras, brushes,
# fonts, sounds, movie clips, cache files, text blocks, linked libraries,
# Asset Browser catalogs, and the remaining bpy.data collections.
# Membrick indexes the sidecar, never the .blend binary, so an agent
# working in Blender can search and recall what is in the project.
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
# src/adapters/blender.rs and docs/blender.md. The version stays /1
# because growth is additive: every field is optional on the reading side
# and unknown fields are ignored, so older dumps keep working.
#
# Every bpy attribute access is guarded: one odd data-block, or an
# attribute renamed between Blender 3.x/4.x/5.x, must never kill the dump.

import json
import os
from datetime import datetime, timezone

import bpy
from bpy.app.handlers import persistent


def _safe(fn, default=None):
    try:
        return fn()
    except Exception:
        return default


def _get(obj, attr, default=None):
    return _safe(lambda: getattr(obj, attr), default)


def _names(items, cap=500):
    result = []
    for item in items or []:
        name = _get(item, "name")
        if name:
            result.append(name)
        if len(result) >= cap:
            break
    return result


def _vec(values):
    return _safe(lambda: [round(float(v), 4) for v in values], None)


def _abspath(filepath):
    if not filepath:
        return None
    return _safe(lambda: bpy.path.abspath(filepath), filepath)


def _catalog_paths():
    """Map Asset Browser catalog UUID -> catalog path, best effort.

    Blender stores only the catalog UUID on the asset; the path lives in
    blender_assets.cats.txt files inside asset libraries. Read the ones we
    can find; unresolved UUIDs are still emitted on their own.
    """
    mapping = {}
    roots = []
    prefs = _get(bpy.context, "preferences")
    filepaths = _get(prefs, "filepaths")
    for library in _get(filepaths, "asset_libraries", []) or []:
        path = _get(library, "path")
        if path:
            roots.append(_abspath(path))
    if bpy.data.filepath:
        roots.append(os.path.dirname(bpy.data.filepath))
    for root in roots:
        if not root:
            continue
        cats = os.path.join(root, "blender_assets.cats.txt")
        try:
            with open(cats, "r", encoding="utf-8") as handle:
                for line in handle:
                    line = line.strip()
                    if not line or line.startswith("#") or ":" not in line:
                        continue
                    uuid, _, rest = line.partition(":")
                    path = rest.rsplit(":", 1)[0] if ":" in rest else rest
                    if uuid and path:
                        mapping[uuid.strip()] = path.strip()
        except Exception:
            continue
    return mapping


_CATALOGS = None


def _common(datablock):
    """Linked-library origin and Asset Browser metadata for one data-block."""
    global _CATALOGS
    entry = {}
    library = _get(datablock, "library")
    if library is not None:
        filepath = _abspath(_get(library, "filepath"))
        entry["library"] = _get(library, "name") or (
            os.path.basename(filepath) if filepath else "library"
        )
        if filepath:
            entry["library_filepath"] = filepath
    if _get(datablock, "override_library") is not None:
        entry["summary"] = "Library override."
    asset = _get(datablock, "asset_data")
    if asset is not None:
        if _CATALOGS is None:
            _CATALOGS = _catalog_paths()
        catalog_id = _get(asset, "catalog_id")
        if catalog_id:
            uuid = str(catalog_id)
            entry["catalog_uuid"] = uuid
            if uuid in _CATALOGS:
                entry["catalog_path"] = _CATALOGS[uuid]
        tags = _names(_get(asset, "tags", []))
        if tags:
            entry["asset_tags"] = tags
        description = _get(asset, "description")
        if description:
            entry["asset_description"] = description
    return entry


def _entry(datablock, fields):
    entry = {"name": datablock.name}
    entry.update({k: v for k, v in fields.items() if v is not None})
    entry.update(_common(datablock))
    return entry


def _node_summary(tree):
    """Counts by node type, named nodes, images and nested groups used."""
    summary = {}
    if tree is None:
        return summary
    counts = {}
    named = []
    images = []
    groups = []
    for node in _get(tree, "nodes", []) or []:
        node_type = _get(node, "type") or _get(node, "bl_idname") or "UNKNOWN"
        counts[node_type] = counts.get(node_type, 0) + 1
        if len(named) < 200:
            named_entry = {"name": node.name, "type": node_type}
            label = _get(node, "label")
            if label:
                named_entry["label"] = label
            named.append(named_entry)
        image = _get(node, "image")
        if image is not None and _get(image, "name"):
            if image.name not in images:
                images.append(image.name)
        group_tree = _get(node, "node_tree")
        if group_tree is not None and _get(group_tree, "name"):
            if group_tree.name not in groups:
                groups.append(group_tree.name)
    if counts:
        summary["node_counts"] = counts
    if named:
        summary["named_nodes"] = named
    if images:
        summary["images"] = images
    if groups:
        summary["node_groups"] = groups
    return summary


def _group_sockets(group):
    """Input/output socket names, across the 3.x and 4.x+ APIs."""
    inputs, outputs = [], []
    interface = _get(group, "interface")
    items = _get(interface, "items_tree") if interface is not None else None
    if items:
        for item in items:
            if _get(item, "item_type") not in (None, "SOCKET"):
                continue
            name = _get(item, "name")
            if not name:
                continue
            if _get(item, "in_out") == "OUTPUT":
                outputs.append(name)
            else:
                inputs.append(name)
        return inputs, outputs
    return _names(_get(group, "inputs", [])), _names(_get(group, "outputs", []))


def _material_summary(material):
    # Material.use_nodes is deprecated in 5.x (gone in 6.0); the node
    # tree's presence is the version-proof signal.
    tree = _get(material, "node_tree")
    fields = {"use_nodes": tree is not None}
    fields["base_color"] = _vec(_get(material, "diffuse_color"))
    if tree is not None:
        for node in _get(tree, "nodes", []) or []:
            if _get(node, "type") == "BSDF_PRINCIPLED":
                inputs = _get(node, "inputs")
                for key, socket in (
                    ("base_color", "Base Color"),
                    ("metallic", "Metallic"),
                    ("roughness", "Roughness"),
                ):
                    found = _safe(lambda s=socket: inputs.get(s))
                    if found is not None:
                        value = _get(found, "default_value")
                        if key == "base_color":
                            fields[key] = _vec(value)
                        elif value is not None:
                            fields[key] = round(float(value), 4)
                break
    entry = _entry(material, fields)
    entry.update(_node_summary(tree))
    return entry


def _render_summary(scene):
    render = _get(scene, "render")
    if render is None:
        return None
    fps_base = _get(render, "fps_base") or 1
    entry = {
        "engine": _get(render, "engine"),
        "resolution": [_get(render, "resolution_x"), _get(render, "resolution_y")],
        "fps": round((_get(render, "fps") or 24) / fps_base, 3),
    }
    cycles = _get(scene, "cycles")
    samples = _get(cycles, "samples") if cycles is not None else None
    if samples is None:
        eevee = _get(scene, "eevee")
        samples = _get(eevee, "taa_render_samples") if eevee is not None else None
    if samples is not None:
        entry["samples"] = int(samples)
    return {k: v for k, v in entry.items() if v is not None}


_DATA_KINDS = {
    "MESH": "mesh",
    "CURVE": "curve",
    "FONT": "curve",
    "SURFACE": "curve",
    "META": "metaball",
    "ARMATURE": "armature",
    "LIGHT": "light",
    "CAMERA": "camera",
    "LATTICE": "lattice",
    "VOLUME": "volume",
    "GPENCIL": "grease_pencil",
    "GREASEPENCIL": "grease_pencil",
    "POINTCLOUD": "point_cloud",
    "SPEAKER": "speaker",
    "LIGHT_PROBE": "light_probe",
}

_SIMULATION_MODIFIERS = {
    "CLOTH": "cloth",
    "FLUID": "fluid",
    "SOFT_BODY": "soft_body",
    "RIGID_BODY": "rigid_body",
    "DYNAMIC_PAINT": "dynamic_paint",
    "OCEAN": "ocean",
    "EXPLODE": "explode",
}


def _simulation_settings(modifier):
    parts = []
    settings = _get(modifier, "settings")
    for attr, label in (
        ("quality", "quality"),
        ("mass", "mass"),
        ("resolution_max", "resolution"),
        ("cache_frame_start", "cache from frame"),
        ("cache_frame_end", "cache to frame"),
    ):
        value = _get(settings, attr) if settings is not None else None
        if value is not None:
            parts.append("%s %s" % (label, value))
    for attr, label in (
        ("fluid_type", "fluid type"),
        ("domain_type", "domain type"),
        ("rigidbody_type", "body type"),
    ):
        value = _get(modifier, attr)
        if value is not None:
            parts.append("%s %s" % (label, value))
    return ", ".join(parts) or None


def _data_users():
    """Map data-block name -> object names using it, for rigs/lights/cameras."""
    users = {}
    for obj in bpy.data.objects:
        data = _get(obj, "data")
        if data is not None and _get(data, "name"):
            users.setdefault(data.name, []).append(obj.name)
    return users


def _action_users():
    """Map action name -> names of data-blocks animating with it.

    Animation data lives on far more than objects: light and camera data,
    materials, worlds, node groups, meshes, and more all carry it. Scan
    every bpy.data collection that can hold it.
    """
    users = {}
    collections = (
        "objects", "meshes", "curves", "metaballs", "armatures", "materials",
        "worlds", "node_groups", "lights", "cameras", "textures", "particles",
        "scenes", "lattices", "volumes", "speakers", "lightprobes", "masks",
        "shape_keys", "linestyles", "movieclips", "cache_files", "sounds",
        "images", "grease_pencils", "grease_pencils_v3",
    )
    for attr in collections:
        for datablock in _get(bpy.data, attr, []) or []:
            anim = _get(datablock, "animation_data")
            if anim is None:
                continue
            actions = []
            action = _get(anim, "action")
            if action is not None:
                actions.append(action)
            for track in _get(anim, "nla_tracks", []) or []:
                for strip in _get(track, "strips", []) or []:
                    strip_action = _get(strip, "action")
                    if strip_action is not None:
                        actions.append(strip_action)
            for found in actions:
                if _get(found, "name") and datablock.name not in users.setdefault(
                    found.name, []
                ):
                    users[found.name].append(datablock.name)
    return users


def _fcurve_count(action):
    legacy = _get(action, "fcurves")
    if legacy is not None:
        return _safe(lambda: len(legacy))
    total = 0
    found = False
    for layer in _get(action, "layers", []) or []:
        for strip in _get(layer, "strips", []) or []:
            # 4.x: strip.channelbag is the bag. 5.x: channelbag became a
            # method and the bags live in strip.channelbags.
            bags = list(_get(strip, "channelbags", []) or [])
            if not bags:
                channelbag = _get(strip, "channelbag")
                if channelbag is not None and not callable(channelbag):
                    bags = [channelbag]
            for bag in bags:
                fcurves = _get(bag, "fcurves")
                if fcurves is not None:
                    found = True
                    total += _safe(lambda: len(fcurves), 0)
    return total if found else None


def _shape_key_names(datablock):
    keys = _get(datablock, "shape_keys")
    if keys is None:
        return []
    return _names(_get(keys, "key_blocks", []))


def _material_names(datablock):
    return _names(
        [m for m in (_get(datablock, "materials", []) or []) if m is not None]
    )


def build_dump():
    global _CATALOGS
    _CATALOGS = None
    scene = bpy.context.scene
    data_users = _data_users()
    action_users = _action_users()

    # Objects, plus the simulations hiding in their modifier stacks.
    objects = []
    simulations = []
    particle_hosts = {}
    for obj in bpy.data.objects:
        data = _get(obj, "data")
        modifier_details = []
        for modifier in _get(obj, "modifiers", []) or []:
            detail = {"name": modifier.name, "type": _get(modifier, "type")}
            group = _get(modifier, "node_group")
            if group is not None and _get(group, "name"):
                detail["node_group"] = group.name
            modifier_details.append(
                {k: v for k, v in detail.items() if v is not None}
            )
            sim_kind = _SIMULATION_MODIFIERS.get(_get(modifier, "type"))
            if sim_kind:
                simulations.append(
                    {
                        "name": "%s %s" % (obj.name, modifier.name),
                        "type": sim_kind,
                        "host": obj.name,
                        "settings": _simulation_settings(modifier),
                    }
                )
        particle_names = []
        for system in _get(obj, "particle_systems", []) or []:
            settings = _get(system, "settings")
            if settings is not None and _get(settings, "name"):
                particle_names.append(settings.name)
                host = particle_hosts.setdefault(
                    settings.name, {"hosts": [], "system_names": []}
                )
                host["hosts"].append(obj.name)
                host["system_names"].append(system.name)
        anim = _get(obj, "animation_data")
        action = _get(anim, "action") if anim is not None else None
        objects.append(
            _entry(
                obj,
                {
                    "type": _get(obj, "type"),
                    "data_name": _get(data, "name") if data is not None else None,
                    "data_kind": _DATA_KINDS.get(_get(obj, "type")),
                    "collections": _names(_get(obj, "users_collection", [])),
                    "materials": [
                        slot.material.name
                        for slot in (_get(obj, "material_slots", []) or [])
                        if _get(slot, "material") is not None
                    ],
                    "modifiers": _names(_get(obj, "modifiers", [])),
                    "modifier_details": modifier_details or None,
                    "constraints": [
                        {"name": c.name, "type": _get(c, "type")}
                        for c in (_get(obj, "constraints", []) or [])
                    ]
                    or None,
                    "vertex_groups": _names(_get(obj, "vertex_groups", [])) or None,
                    "shape_keys": _shape_key_names(data) or None,
                    "particle_systems": particle_names or None,
                    "action": _get(action, "name") if action is not None else None,
                    "parent": _get(_get(obj, "parent"), "name"),
                    "location": _vec(_get(obj, "location")),
                    "dimensions": _vec(_get(obj, "dimensions")),
                    "properties": _safe(lambda: list(obj.keys())) or None,
                },
            )
        )
    # Scene-level rigid body world, when present.
    rigid = _get(scene, "rigidbody_world")
    if rigid is not None:
        simulations.append(
            {
                "name": "%s Rigid Body World" % scene.name,
                "type": "rigid_body_world",
                "settings": "steps per second %s, solver iterations %s"
                % (
                    _get(rigid, "steps_per_second"),
                    _get(rigid, "solver_iterations"),
                ),
            }
        )
    simulations = [
        {k: v for k, v in sim.items() if v is not None} for sim in simulations
    ]

    # Collection parents, from every scene's collection tree.
    parents = {}

    def walk(collection, parent_name):
        for child in _get(collection, "children", []) or []:
            parents[child.name] = parent_name
            walk(child, child.name)

    for each_scene in bpy.data.scenes:
        walk(_get(each_scene, "collection"), None)
    collections = [
        _entry(
            collection,
            {
                "parent": parents.get(collection.name),
                "children": _names(_get(collection, "children", [])) or None,
                "objects": _names(_get(collection, "objects", [])),
            },
        )
        for collection in bpy.data.collections
    ]

    # Which materials and worlds use each image.
    image_materials = {}
    for material in bpy.data.materials:
        for image_name in _node_summary(_get(material, "node_tree")).get("images", []):
            image_materials.setdefault(image_name, []).append(material.name)
    image_worlds = {}
    worlds = []
    for world in bpy.data.worlds:
        summary = _node_summary(_get(world, "node_tree"))
        for image_name in summary.get("images", []):
            image_worlds.setdefault(image_name, []).append(world.name)
        environment = None
        tree = _get(world, "node_tree")
        for node in _get(tree, "nodes", []) or []:
            if _get(node, "type") == "TEX_ENVIRONMENT":
                image = _get(node, "image")
                environment = _get(image, "name") if image is not None else None
                break
        entry = _entry(
            world,
            {
                # World.use_nodes is deprecated in 5.x; tree presence is
                # the version-proof signal.
                "use_nodes": tree is not None,
                "color": _vec(_get(world, "color")),
                "environment_texture": environment,
            },
        )
        entry.update(summary)
        worlds.append(entry)

    scenes = []
    view_layers = []
    for each_scene in bpy.data.scenes:
        sequencer = _get(each_scene, "sequence_editor")
        strips = []
        if sequencer is not None:
            for strip in _get(sequencer, "sequences_all", []) or []:
                strips.append(
                    "%s (%s)" % (strip.name, _get(strip, "type") or "strip")
                )
        scenes.append(
            _entry(
                each_scene,
                {
                    "world": _get(_get(each_scene, "world"), "name"),
                    "camera": _get(_get(each_scene, "camera"), "name"),
                    "frame_range": [
                        _get(each_scene, "frame_start"),
                        _get(each_scene, "frame_end"),
                    ],
                    "sequencer_strips": strips or None,
                    "render": _render_summary(each_scene),
                },
            )
        )
        for layer in _get(each_scene, "view_layers", []) or []:
            enabled, excluded = [], []

            def walk_layer(layer_collection):
                for child in _get(layer_collection, "children", []) or []:
                    collection = _get(child, "collection")
                    name = _get(collection, "name") if collection is not None else None
                    if name:
                        if _get(child, "exclude"):
                            excluded.append(name)
                        else:
                            enabled.append(name)
                    walk_layer(child)

            walk_layer(_get(layer, "layer_collection"))
            active = _get(_get(layer, "objects"), "active")
            view_layers.append(
                _entry(
                    layer,
                    {
                        "scene": each_scene.name,
                        "enabled_collections": enabled or None,
                        "excluded_collections": excluded or None,
                        "active_object": _get(active, "name"),
                    },
                )
            )

    # Blender 5.x moved the compositor to scene.compositing_node_group and
    # dropped scene.node_tree; Scene.use_nodes is deprecated there.
    compositor = None
    compositor_tree = _get(scene, "compositing_node_group")
    if compositor_tree is None:
        # Legacy path; only touch the deprecated use_nodes when the old
        # node_tree attribute exists at all.
        legacy_tree = _get(scene, "node_tree")
        if legacy_tree is not None and _get(scene, "use_nodes"):
            compositor_tree = legacy_tree
    if compositor_tree is not None:
        compositor = {"name": "Compositor", "scene": scene.name}
        compositor.update(_node_summary(compositor_tree))

    meshes = [
        _entry(
            mesh,
            {
                "vertices": _safe(lambda: len(mesh.vertices)),
                "edges": _safe(lambda: len(mesh.edges)),
                "polygons": _safe(lambda: len(mesh.polygons)),
                "materials": _material_names(mesh) or None,
                "shape_keys": _shape_key_names(mesh) or None,
                "uv_maps": _names(_get(mesh, "uv_layers", [])) or None,
                "attributes": _names(_get(mesh, "attributes", [])) or None,
            },
        )
        for mesh in bpy.data.meshes
    ]

    curves = []
    for curve in bpy.data.curves:
        points = 0
        for spline in _get(curve, "splines", []) or []:
            points += _safe(lambda: len(spline.bezier_points), 0)
            points += _safe(lambda: len(spline.points), 0)
        body = _get(curve, "body")
        # Curve data-blocks have no .type; the RNA class says which kind.
        curve_type = {
            "TextCurve": "FONT",
            "SurfaceCurve": "SURFACE",
            "Curve": "CURVE",
        }.get(_get(_get(curve, "bl_rna"), "identifier"))
        curves.append(
            _entry(
                curve,
                {
                    "type": curve_type,
                    "splines": _safe(lambda: len(curve.splines)),
                    "points": points or None,
                    "body": body[:500] if body else None,
                    "materials": _material_names(curve) or None,
                    "shape_keys": _shape_key_names(curve) or None,
                    "bevel_depth": _get(curve, "bevel_depth"),
                    "extrude": _get(curve, "extrude"),
                },
            )
        )

    metaballs = [
        _entry(
            metaball,
            {
                "elements": _safe(lambda: len(metaball.elements)),
                "resolution": _get(metaball, "resolution"),
                "materials": _material_names(metaball) or None,
            },
        )
        for metaball in bpy.data.metaballs
    ]

    armatures = [
        _entry(
            armature,
            {
                "bones": _names(_get(armature, "bones", [])) or None,
                "bone_count": _safe(lambda: len(armature.bones)),
                "pose_position": _get(armature, "pose_position"),
                "objects": data_users.get(armature.name) or None,
            },
        )
        for armature in bpy.data.armatures
    ]

    actions = []
    for action in bpy.data.actions:
        common = _common(action)
        catalog = common.get("catalog_path", "")
        tags = common.get("asset_tags", [])
        pose_asset = bool(
            "pose" in catalog.lower()
            or any("pose" in tag.lower() for tag in tags)
        )
        entry = {
            "name": action.name,
            "frame_range": _vec(_get(action, "frame_range")),
            "fcurve_count": _fcurve_count(action),
            "markers": _names(_get(action, "pose_markers", [])) or None,
            "users": action_users.get(action.name) or None,
            "pose_asset": True if pose_asset else None,
        }
        entry = {k: v for k, v in entry.items() if v is not None}
        entry.update(common)
        actions.append(entry)

    node_groups = []
    for group in bpy.data.node_groups:
        inputs, outputs = _group_sockets(group)
        bl_idname = _get(group, "bl_idname") or ""
        group_type = _get(group, "type") or bl_idname.replace("NodeTree", "").upper()
        entry = _entry(
            group,
            {
                "type": group_type or None,
                "inputs": inputs or None,
                "outputs": outputs or None,
            },
        )
        entry.update(_node_summary(group))
        node_groups.append(entry)

    images = [
        _entry(
            image,
            {
                "filepath": _abspath(_get(image, "filepath")),
                "colorspace": _get(_get(image, "colorspace_settings"), "name"),
                "size": _safe(lambda: list(image.size)),
                "packed": _get(image, "packed_file") is not None,
                "source": _get(image, "source"),
                "alpha_mode": _get(image, "alpha_mode"),
                "used_by_materials": image_materials.get(image.name) or None,
                "used_by_worlds": image_worlds.get(image.name) or None,
            },
        )
        for image in bpy.data.images
    ]

    textures = []
    for texture in bpy.data.textures:
        image = _get(texture, "image")
        entry = _entry(
            texture,
            {
                "type": _get(texture, "type"),
                "image": _get(image, "name") if image is not None else None,
            },
        )
        if _get(texture, "use_nodes"):
            entry.update(_node_summary(_get(texture, "node_tree")))
        textures.append(entry)

    particle_systems = []
    for settings in bpy.data.particles:
        hosts = particle_hosts.get(settings.name, {})
        particle_systems.append(
            _entry(
                settings,
                {
                    "type": _get(settings, "type"),
                    "count": _get(settings, "count"),
                    "emit_from": _get(settings, "emit_from"),
                    "physics_type": _get(settings, "physics_type"),
                    "hair_length": _get(settings, "hair_length"),
                    "render_type": _get(settings, "render_type"),
                    "hosts": hosts.get("hosts") or None,
                    "system_names": hosts.get("system_names") or None,
                },
            )
        )

    lights = [
        _entry(
            light,
            {
                "type": _get(light, "type"),
                "energy": _get(light, "energy"),
                "color": _vec(_get(light, "color")),
                "shape": _get(light, "shape"),
                "size": _get(light, "size"),
                "users": data_users.get(light.name) or None,
            },
        )
        for light in bpy.data.lights
    ]

    cameras = [
        _entry(
            camera,
            {
                "type": _get(camera, "type"),
                "lens": _get(camera, "lens"),
                "sensor_width": _get(camera, "sensor_width"),
                "clip_start": _get(camera, "clip_start"),
                "clip_end": _get(camera, "clip_end"),
                "users": data_users.get(camera.name) or None,
            },
        )
        for camera in bpy.data.cameras
    ]

    brushes = []
    for brush in bpy.data.brushes:
        mode = None
        for attr, label in (
            ("use_paint_sculpt", "sculpt"),
            ("use_paint_image", "image paint"),
            ("use_paint_vertex", "vertex paint"),
            ("use_paint_weight", "weight paint"),
            ("use_paint_grease_pencil", "grease pencil"),
            ("use_sculpt_grease_pencil", "grease pencil sculpt"),
        ):
            if _get(brush, attr):
                mode = label
                break
        texture = _get(brush, "texture")
        brushes.append(
            _entry(
                brush,
                {
                    "mode": mode,
                    "size": _get(brush, "size"),
                    "strength": _get(brush, "strength"),
                    "texture": _get(texture, "name") if texture is not None else None,
                },
            )
        )

    fonts = [
        _entry(
            font,
            {
                "filepath": _abspath(_get(font, "filepath")),
                "packed": _get(font, "packed_file") is not None,
            },
        )
        for font in bpy.data.fonts
    ]

    sounds = [
        _entry(
            sound,
            {
                "filepath": _abspath(_get(sound, "filepath")),
                "packed": _get(sound, "packed_file") is not None,
                "duration": _get(sound, "duration"),
            },
        )
        for sound in bpy.data.sounds
    ]

    movie_clips = [
        _entry(
            clip,
            {
                "filepath": _abspath(_get(clip, "filepath")),
                "size": _safe(lambda: list(clip.size)),
                "frame_duration": _get(clip, "frame_duration"),
                "source": _get(clip, "source"),
            },
        )
        for clip in bpy.data.movieclips
    ]

    cache_files = [
        _entry(
            cache,
            {
                "filepath": _abspath(_get(cache, "filepath")),
                "scale": _get(cache, "scale"),
                "is_sequence": _get(cache, "is_sequence"),
            },
        )
        for cache in _get(bpy.data, "cache_files", []) or []
    ]

    text_blocks = []
    for text in bpy.data.texts:
        lines = _get(text, "lines", []) or []
        excerpt = None
        for line in lines:
            body = (_get(line, "body") or "").strip()
            if body:
                excerpt = body[:120]
                break
        text_blocks.append(
            _entry(text, {"lines": len(lines), "excerpt": excerpt})
        )

    # Linked libraries and the data-blocks that come from each.
    collection_kinds = {
        "objects": "object",
        "meshes": "mesh",
        "curves": "curve",
        "metaballs": "metaball",
        "armatures": "armature",
        "actions": "action",
        "materials": "material",
        "collections": "collection",
        "node_groups": "node_group",
        "images": "image",
        "textures": "texture",
        "particles": "particle_system",
        "lights": "light",
        "cameras": "camera",
        "brushes": "brush",
        "fonts": "font",
        "sounds": "sound",
        "movieclips": "movie_clip",
        "cache_files": "cache_file",
        "texts": "text_block",
        "worlds": "world",
        "scenes": "scene",
        "lattices": "lattice",
        "volumes": "volume",
        "pointclouds": "point_cloud",
        "speakers": "speaker",
        "lightprobes": "light_probe",
        "masks": "mask",
        "palettes": "palette",
        "paint_curves": "paint_curve",
        "shape_keys": "shape_key",
        "linestyles": "line_style",
    }
    library_blocks = {}
    for attr, kind in collection_kinds.items():
        for datablock in _get(bpy.data, attr, []) or []:
            library = _get(datablock, "library")
            if library is not None:
                key = _get(library, "name") or _abspath(_get(library, "filepath"))
                library_blocks.setdefault(key, []).append(
                    {"kind": kind, "name": datablock.name}
                )
    libraries = []
    for library in bpy.data.libraries:
        filepath = _abspath(_get(library, "filepath"))
        name = _get(library, "name") or (
            os.path.basename(filepath) if filepath else "library"
        )
        libraries.append(
            {
                "name": name,
                "filepath": filepath,
                "data_blocks": library_blocks.get(name)
                or library_blocks.get(filepath)
                or None,
            }
        )
    libraries = [
        {k: v for k, v in library.items() if v is not None} for library in libraries
    ]

    # Catch-all for the remaining bpy.data collections.
    def generic(attr, kind, summarize):
        entries = []
        for datablock in _get(bpy.data, attr, []) or []:
            fields = _safe(lambda: summarize(datablock), {}) or {}
            entry = {"kind": kind, "name": datablock.name}
            entry.update({k: v for k, v in fields.items() if v is not None})
            entry.update(_common(datablock))
            entries.append(entry)
        return entries

    data_blocks = []
    data_blocks += generic(
        "lattices",
        "lattice",
        lambda d: {
            "summary": "Lattice %sx%sx%s points."
            % (_get(d, "points_u"), _get(d, "points_v"), _get(d, "points_w"))
        },
    )
    data_blocks += generic(
        "volumes",
        "volume",
        lambda d: {
            "summary": "Volume grids: %s."
            % ", ".join(_names(_get(d, "grids", [])) or ["none"])
        },
    )
    for attr in ("grease_pencils", "grease_pencils_v3"):
        data_blocks += generic(
            attr,
            "grease_pencil",
            lambda d: {
                "summary": "Grease pencil layers: %s."
                % ", ".join(_names(_get(d, "layers", [])) or ["none"])
            },
        )
    data_blocks += generic(
        "pointclouds",
        "point_cloud",
        lambda d: {
            "summary": "Point cloud, %s points."
            % _safe(lambda: len(d.points), "unknown")
        },
    )
    data_blocks += generic(
        "speakers",
        "speaker",
        lambda d: {
            "summary": "Speaker, volume %s." % _get(d, "volume"),
            "links": (
                [{"kind": "sound", "name": d.sound.name}]
                if _get(d, "sound") is not None
                else None
            ),
        },
    )
    data_blocks += generic(
        "lightprobes",
        "light_probe",
        lambda d: {"summary": "Light probe, type %s." % _get(d, "type")},
    )
    data_blocks += generic(
        "masks",
        "mask",
        lambda d: {
            "summary": "Mask layers: %s."
            % ", ".join(_names(_get(d, "layers", [])) or ["none"])
        },
    )
    data_blocks += generic(
        "palettes",
        "palette",
        lambda d: {
            "summary": "Color palette, %s colors."
            % _safe(lambda: len(d.colors), "unknown")
        },
    )
    data_blocks += generic(
        "paint_curves",
        "paint_curve",
        lambda d: {
            "summary": "Paint curve, %s points."
            % _safe(lambda: len(d.points), "unknown")
        },
    )
    data_blocks += generic(
        "shape_keys",
        "shape_key",
        lambda d: {
            "summary": "Shape keys: %s."
            % ", ".join(_names(_get(d, "key_blocks", [])) or ["none"])
        },
    )
    data_blocks += generic(
        "linestyles",
        "line_style",
        lambda d: {"summary": "Freestyle line style, thickness %s." % _get(d, "thickness")},
    )
    data_blocks += generic("workspaces", "workspace", lambda d: {})
    data_blocks += generic("screens", "screen", lambda d: {})

    dump = {
        "schema": "membrick-blender-dump/1",
        "scene": scene.name,
        "dumped_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "blend_file": os.path.basename(bpy.data.filepath),
        "scenes": scenes,
        "view_layers": view_layers,
        "worlds": worlds,
        "objects": objects,
        "meshes": meshes,
        "curves": curves,
        "metaballs": metaballs,
        "armatures": armatures,
        "actions": actions,
        "materials": [_material_summary(m) for m in bpy.data.materials],
        "collections": collections,
        "node_groups": node_groups,
        "images": images,
        "textures": textures,
        "particle_systems": particle_systems,
        "simulations": simulations,
        "lights": lights,
        "cameras": cameras,
        "brushes": brushes,
        "fonts": fonts,
        "sounds": sounds,
        "movie_clips": movie_clips,
        "cache_files": cache_files,
        "text_blocks": text_blocks,
        "libraries": libraries,
        "data_blocks": data_blocks,
        "render": _render_summary(scene),
    }
    if compositor is not None:
        dump["compositor"] = compositor
    return dump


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
