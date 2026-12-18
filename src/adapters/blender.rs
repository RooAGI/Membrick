//! Blender source adapter.
//!
//! Membrick does not look inside `.blend` files. A Blender file is indexed
//! through a scene dump next to it: `scene.blend.json`, written by
//! `scripts/blender_dump.py` inside Blender (on save, or headless), by an
//! agent, or by hand. The adapter only reads the dump. A `.blend` without a
//! dump is skipped, like an image without a description, and a malformed
//! dump skips only its own file.
//!
//! One document per Blender data-block, because data-blocks are the unit
//! artists ask about: "which material is the scratched metal" should return
//! the material, not a whole scene file. Every asset type Blender stores is
//! covered: scenes, view layers, worlds, compositors, objects, meshes,
//! curves, metaballs, armatures, actions, materials, collections, node
//! groups, images, textures, particle systems, simulations, lights,
//! cameras, brushes, fonts, sounds, movie clips, cache files, text blocks,
//! libraries, asset catalogs, and a generic `data_blocks` catch-all for the
//! remaining `bpy.data` collections (lattices, volumes, grease pencil,
//! point clouds, speakers, light probes, masks, palettes, shape keys, and
//! the like).
//!
//! Document ids are `<blend rel path>#<type>/<name>`, stable across
//! re-ingests so supersession tracks the same data-block over time.
//! `group_id` is the `.blend` file. Links run from a data-block to the
//! data-blocks it uses: object to materials, collections, parent, its data
//! block, action, and particle systems; material and world to their images
//! and nested node groups; action to the objects using it; particle system
//! and simulation to their host object; any linked data-block to its
//! library; any asset to its Asset Browser catalog.
//!
//! Lights and cameras get their own documents (`#light/…`, `#camera/…`)
//! beside the object document, because the light/camera data-block is the
//! reusable asset and can be shared by several objects. The object document
//! links to it. Doc ids never collide because the kind differs.
//!
//! # Sidecar schema (`membrick-blender-dump/1`)
//!
//! The schema version stays `/1`: growth is additive. Every field is
//! optional and unknown fields are ignored, so a v1 dump from the first
//! producer still ingests, and producers may emit any subset. Top-level
//! arrays, one per data-block kind:
//!
//! `scenes`, `view_layers`, `worlds`, `compositor`, `objects`, `meshes`,
//! `curves`, `metaballs`, `armatures`, `actions`, `materials`,
//! `collections`, `node_groups`, `images`, `textures`,
//! `particle_systems`, `simulations`, `lights`, `cameras`, `brushes`,
//! `fonts`, `sounds`, `movie_clips`, `cache_files`, `text_blocks`,
//! `libraries`, and `data_blocks` (generic catch-all with an explicit
//! `kind`). The legacy top-level `scene` + `render` pair is still accepted
//! when `scenes` is absent.
//!
//! Every entry may carry the common fields `library` / `library_filepath`
//! (set when the data-block is linked from another `.blend`),
//! `catalog_path` / `catalog_uuid` / `asset_tags` / `asset_description`
//! (Asset Browser metadata), and `summary` (free text). Node-bearing
//! entries (materials, worlds, node groups, compositor, textures) may
//! carry `node_counts` (map of node type to count), `named_nodes`
//! (`{name, type, label}`), `images`, and `node_groups` (nested groups).
//!
//! ```json
//! {
//!   "schema": "membrick-blender-dump/1",
//!   "scene": "Christmas",
//!   "dumped_at": "2026-12-17T19:00:00Z",
//!   "blend_file": "christmas.blend",
//!   "objects": [
//!     {"name": "Tree", "type": "MESH", "data_name": "TreeMesh",
//!      "data_kind": "mesh", "collections": ["Holiday"],
//!      "materials": ["PineGreen"], "modifiers": ["Subdivision"],
//!      "location": [0.0, 0.0, 1.2], "dimensions": [1.8, 1.8, 3.4]}
//!   ],
//!   "materials": [
//!     {"name": "OrnamentRed", "use_nodes": true, "metallic": 0.9,
//!      "roughness": 0.25, "summary": "deep red and gold, no silver",
//!      "images": ["ornament_roughness.png"],
//!      "node_counts": {"BSDF_PRINCIPLED": 1, "TEX_IMAGE": 1}}
//!   ],
//!   "images": [
//!     {"name": "ornament_roughness.png",
//!      "filepath": "//textures/ornament_roughness.png",
//!      "colorspace": "Non-Color", "size": [1024, 1024], "packed": false}
//!   ],
//!   "render": {"engine": "CYCLES", "resolution": [1920, 1080],
//!              "fps": 24, "samples": 128}
//! }
//! ```

use anyhow::Result;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::adapters::markdown::{MarkdownCorpus, SourcePage};
use crate::adapters::{
    scan_files_with_text, scanned_file_tier0_record, AdapterInput, SourceAdapter,
};
use crate::graph::normalize_concept;
use crate::source::SourceDocument;

/// Extension of a Blender file. Matching is case insensitive because some
/// pipelines write `.BLEND`.
const BLEND_EXTENSION: &str = "blend";

/// Suffix appended to the full `.blend` file name for its scene dump:
/// `scene.blend` is described by `scene.blend.json`.
const SIDECAR_SUFFIX: &str = ".json";

/// Filter keys copied from tier-0 metadata onto Blender documents, in both
/// the adapter ingest path and the project-graph path.
pub(crate) const BLENDER_FILTER_KEYS: [&str; 5] =
    ["type", "blend_file", "collection", "catalog", "library"];

#[derive(Debug, Default, Clone, Copy)]
pub struct BlenderAdapter;

impl SourceAdapter for BlenderAdapter {
    fn name(&self) -> &'static str {
        "blender"
    }

    fn supports(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(is_blend_extension)
    }

    fn ingest(&self, input: &AdapterInput<'_>) -> Result<Vec<SourceDocument>> {
        let corpus = build_blender_corpus(
            input.root,
            input.max_bytes,
            input.max_files,
            input.max_depth,
            input.max_total_bytes,
        )?;
        // Resolve page links (concepts) to document ids within this corpus.
        let concept_to_doc: HashMap<String, String> = corpus
            .pages
            .iter()
            .map(|page| (page.concept.clone(), page.rel_path.clone()))
            .collect();
        Ok(corpus
            .pages
            .into_iter()
            .zip(corpus.tier0_records)
            .map(|(page, record)| {
                let mut filters = BTreeMap::new();
                for key in BLENDER_FILTER_KEYS {
                    if let Some(value) = record.metadata.get(key) {
                        filters.insert(key.to_string(), value.clone());
                    }
                }
                SourceDocument {
                    doc_id: page.rel_path.clone(),
                    source: page.rel_path,
                    content: page.content.into(),
                    concept: page.raw_concept,
                    group_id: record.metadata.get("group_id").cloned(),
                    filters,
                    headings: page.headings,
                    links: page
                        .links
                        .iter()
                        .filter_map(|concept| concept_to_doc.get(concept.as_str()))
                        .map(|doc_id| doc_id.to_string())
                        .collect(),
                    timestamp: record.timestamp,
                    doc_length: record.doc_length,
                    author_agent: None,
                    key_phrases: Vec::new(),
                    key_phrase_extraction_hash: String::new(),
                }
            })
            .collect())
    }
}

/// Whether an extension names a Blender file.
pub(crate) fn is_blend_extension(extension: &str) -> bool {
    extension.eq_ignore_ascii_case(BLEND_EXTENSION)
}

/// Whether a path is a Blender scene dump (`scene.blend.json`).
pub(crate) fn is_blend_sidecar_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.len() > BLEND_EXTENSION.len() + SIDECAR_SUFFIX.len() + 1
                && name
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{BLEND_EXTENSION}{SIDECAR_SUFFIX}"))
        })
}

/// The scene dump for a `.blend` file, when one exists.
fn sidecar_path(blend_path: &Path) -> Option<PathBuf> {
    let mut name = blend_path.as_os_str().to_owned();
    name.push(SIDECAR_SUFFIX);
    let sidecar = PathBuf::from(name);
    sidecar.is_file().then_some(sidecar)
}

/// Fields any data-block entry may carry: linked-library origin, Asset
/// Browser metadata, and free-text summary.
#[derive(Debug, Default, Deserialize)]
struct Common {
    #[serde(default)]
    library: Option<String>,
    #[serde(default)]
    library_filepath: Option<String>,
    #[serde(default)]
    catalog_path: Option<String>,
    #[serde(default)]
    catalog_uuid: Option<String>,
    #[serde(default)]
    asset_tags: Vec<String>,
    #[serde(default)]
    asset_description: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

/// Node-tree summary carried by materials, worlds, node groups, the
/// compositor, and node textures.
#[derive(Debug, Default, Deserialize)]
struct NodeSummary {
    #[serde(default)]
    node_counts: BTreeMap<String, u64>,
    #[serde(default)]
    named_nodes: Vec<DumpNamedNode>,
    #[serde(default)]
    images: Vec<String>,
    #[serde(default)]
    node_groups: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct DumpNamedNode {
    name: String,
    #[serde(default, rename = "type")]
    node_type: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

/// One parsed scene dump. All fields optional; unknown fields ignored.
#[derive(Debug, Default, Deserialize)]
struct SceneDump {
    #[serde(default)]
    scene: Option<String>,
    #[serde(default)]
    dumped_at: Option<String>,
    #[serde(default)]
    scenes: Vec<DumpScene>,
    #[serde(default)]
    view_layers: Vec<DumpViewLayer>,
    #[serde(default)]
    worlds: Vec<DumpWorld>,
    #[serde(default)]
    compositor: Option<DumpCompositor>,
    #[serde(default)]
    objects: Vec<DumpObject>,
    #[serde(default)]
    meshes: Vec<DumpMesh>,
    #[serde(default)]
    curves: Vec<DumpCurve>,
    #[serde(default)]
    metaballs: Vec<DumpMetaball>,
    #[serde(default)]
    armatures: Vec<DumpArmature>,
    #[serde(default)]
    actions: Vec<DumpAction>,
    #[serde(default)]
    materials: Vec<DumpMaterial>,
    #[serde(default)]
    collections: Vec<DumpCollection>,
    #[serde(default)]
    node_groups: Vec<DumpNodeGroup>,
    #[serde(default)]
    images: Vec<DumpImage>,
    #[serde(default)]
    textures: Vec<DumpTexture>,
    #[serde(default)]
    particle_systems: Vec<DumpParticleSystem>,
    #[serde(default)]
    simulations: Vec<DumpSimulation>,
    #[serde(default)]
    lights: Vec<DumpLight>,
    #[serde(default)]
    cameras: Vec<DumpCamera>,
    #[serde(default)]
    brushes: Vec<DumpBrush>,
    #[serde(default)]
    fonts: Vec<DumpFileAsset>,
    #[serde(default)]
    sounds: Vec<DumpSound>,
    #[serde(default)]
    movie_clips: Vec<DumpMovieClip>,
    #[serde(default)]
    cache_files: Vec<DumpCacheFile>,
    #[serde(default)]
    text_blocks: Vec<DumpTextBlock>,
    #[serde(default)]
    libraries: Vec<DumpLibrary>,
    #[serde(default)]
    data_blocks: Vec<DumpGenericBlock>,
    #[serde(default)]
    render: Option<DumpRender>,
}

#[derive(Debug, Default, Deserialize)]
struct DumpScene {
    name: String,
    #[serde(default)]
    world: Option<String>,
    #[serde(default)]
    camera: Option<String>,
    #[serde(default)]
    frame_range: Option<Vec<f64>>,
    #[serde(default)]
    sequencer_strips: Vec<String>,
    #[serde(default)]
    render: Option<DumpRender>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpViewLayer {
    name: String,
    #[serde(default)]
    scene: Option<String>,
    #[serde(default)]
    enabled_collections: Vec<String>,
    #[serde(default)]
    excluded_collections: Vec<String>,
    #[serde(default)]
    active_object: Option<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpWorld {
    name: String,
    #[serde(default)]
    use_nodes: Option<bool>,
    #[serde(default)]
    color: Option<Vec<f64>>,
    #[serde(default)]
    environment_texture: Option<String>,
    #[serde(flatten)]
    nodes: NodeSummary,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpCompositor {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    scene: Option<String>,
    #[serde(flatten)]
    nodes: NodeSummary,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpObject {
    name: String,
    #[serde(default, rename = "type")]
    object_type: Option<String>,
    #[serde(default)]
    data_name: Option<String>,
    #[serde(default)]
    data_kind: Option<String>,
    #[serde(default)]
    collections: Vec<String>,
    #[serde(default)]
    materials: Vec<String>,
    #[serde(default)]
    modifiers: Vec<String>,
    #[serde(default)]
    modifier_details: Vec<DumpModifier>,
    #[serde(default)]
    constraints: Vec<DumpNamedType>,
    #[serde(default)]
    vertex_groups: Vec<String>,
    #[serde(default)]
    shape_keys: Vec<String>,
    #[serde(default)]
    particle_systems: Vec<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    location: Option<Vec<f64>>,
    #[serde(default)]
    dimensions: Option<Vec<f64>>,
    #[serde(default)]
    properties: Vec<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpModifier {
    name: String,
    #[serde(default, rename = "type")]
    modifier_type: Option<String>,
    #[serde(default)]
    node_group: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct DumpNamedType {
    name: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct DumpMesh {
    name: String,
    #[serde(default)]
    vertices: Option<u64>,
    #[serde(default)]
    edges: Option<u64>,
    #[serde(default)]
    polygons: Option<u64>,
    #[serde(default)]
    materials: Vec<String>,
    #[serde(default)]
    shape_keys: Vec<String>,
    #[serde(default)]
    uv_maps: Vec<String>,
    #[serde(default)]
    attributes: Vec<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpCurve {
    name: String,
    #[serde(default, rename = "type")]
    curve_type: Option<String>,
    #[serde(default)]
    splines: Option<u64>,
    #[serde(default)]
    points: Option<u64>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    materials: Vec<String>,
    #[serde(default)]
    shape_keys: Vec<String>,
    #[serde(default)]
    bevel_depth: Option<f64>,
    #[serde(default)]
    extrude: Option<f64>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpMetaball {
    name: String,
    #[serde(default)]
    elements: Option<u64>,
    #[serde(default)]
    resolution: Option<f64>,
    #[serde(default)]
    materials: Vec<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpArmature {
    name: String,
    #[serde(default)]
    bones: Vec<String>,
    #[serde(default)]
    bone_count: Option<u64>,
    #[serde(default)]
    pose_position: Option<String>,
    #[serde(default)]
    objects: Vec<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpAction {
    name: String,
    #[serde(default)]
    frame_range: Option<Vec<f64>>,
    #[serde(default)]
    fcurve_count: Option<u64>,
    #[serde(default)]
    markers: Vec<String>,
    #[serde(default)]
    users: Vec<String>,
    #[serde(default)]
    pose_asset: Option<bool>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpMaterial {
    name: String,
    #[serde(default)]
    use_nodes: Option<bool>,
    #[serde(default)]
    base_color: Option<Vec<f64>>,
    #[serde(default)]
    metallic: Option<f64>,
    #[serde(default)]
    roughness: Option<f64>,
    #[serde(flatten)]
    nodes: NodeSummary,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpCollection {
    name: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    children: Vec<String>,
    #[serde(default)]
    objects: Vec<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpNodeGroup {
    name: String,
    #[serde(default, rename = "type")]
    group_type: Option<String>,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    outputs: Vec<String>,
    #[serde(flatten)]
    nodes: NodeSummary,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpImage {
    name: String,
    #[serde(default)]
    filepath: Option<String>,
    #[serde(default)]
    colorspace: Option<String>,
    #[serde(default)]
    size: Option<Vec<u64>>,
    #[serde(default)]
    packed: Option<bool>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    alpha_mode: Option<String>,
    #[serde(default)]
    used_by_materials: Vec<String>,
    #[serde(default)]
    used_by_worlds: Vec<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpTexture {
    name: String,
    #[serde(default, rename = "type")]
    texture_type: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(flatten)]
    nodes: NodeSummary,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpParticleSystem {
    name: String,
    #[serde(default, rename = "type")]
    particle_type: Option<String>,
    #[serde(default)]
    count: Option<u64>,
    #[serde(default)]
    emit_from: Option<String>,
    #[serde(default)]
    physics_type: Option<String>,
    #[serde(default)]
    hair_length: Option<f64>,
    #[serde(default)]
    render_type: Option<String>,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default)]
    system_names: Vec<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpSimulation {
    name: String,
    #[serde(default, rename = "type")]
    simulation_type: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    settings: Option<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpLight {
    name: String,
    #[serde(default, rename = "type")]
    light_type: Option<String>,
    #[serde(default)]
    energy: Option<f64>,
    #[serde(default)]
    color: Option<Vec<f64>>,
    #[serde(default)]
    shape: Option<String>,
    #[serde(default)]
    size: Option<f64>,
    #[serde(default)]
    users: Vec<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpCamera {
    name: String,
    #[serde(default, rename = "type")]
    camera_type: Option<String>,
    #[serde(default)]
    lens: Option<f64>,
    #[serde(default)]
    sensor_width: Option<f64>,
    #[serde(default)]
    clip_start: Option<f64>,
    #[serde(default)]
    clip_end: Option<f64>,
    #[serde(default)]
    users: Vec<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpBrush {
    name: String,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    size: Option<f64>,
    #[serde(default)]
    strength: Option<f64>,
    #[serde(default)]
    texture: Option<String>,
    #[serde(flatten)]
    common: Common,
}

/// Fonts and other plain file-backed assets.
#[derive(Debug, Default, Deserialize)]
struct DumpFileAsset {
    name: String,
    #[serde(default)]
    filepath: Option<String>,
    #[serde(default)]
    packed: Option<bool>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpSound {
    name: String,
    #[serde(default)]
    filepath: Option<String>,
    #[serde(default)]
    packed: Option<bool>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpMovieClip {
    name: String,
    #[serde(default)]
    filepath: Option<String>,
    #[serde(default)]
    size: Option<Vec<u64>>,
    #[serde(default)]
    frame_duration: Option<u64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpCacheFile {
    name: String,
    #[serde(default)]
    filepath: Option<String>,
    #[serde(default)]
    scale: Option<f64>,
    #[serde(default)]
    is_sequence: Option<bool>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpTextBlock {
    name: String,
    #[serde(default)]
    lines: Option<u64>,
    #[serde(default)]
    excerpt: Option<String>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpLibrary {
    name: String,
    #[serde(default)]
    filepath: Option<String>,
    #[serde(default)]
    data_blocks: Vec<DumpLibraryBlock>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpLibraryBlock {
    kind: String,
    name: String,
}

/// Catch-all for the remaining `bpy.data` collections. The producer states
/// the kind explicitly (`lattice`, `volume`, `grease_pencil`, …).
#[derive(Debug, Default, Deserialize)]
struct DumpGenericBlock {
    kind: String,
    name: String,
    #[serde(default)]
    links: Vec<DumpLibraryBlock>,
    #[serde(flatten)]
    common: Common,
}

#[derive(Debug, Default, Deserialize)]
struct DumpRender {
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    resolution: Option<Vec<u64>>,
    #[serde(default)]
    fps: Option<f64>,
    #[serde(default)]
    samples: Option<u64>,
}

/// Graph concept key for one data-block. The file stem and type keep the
/// key unique when two files, or an object and a material, share a name.
fn concept_key(blend_rel_path: &str, kind: &str, name: &str) -> String {
    let stem = Path::new(blend_rel_path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(blend_rel_path);
    normalize_concept(&format!("{stem} {kind} {name}"))
}

fn doc_id(blend_rel_path: &str, kind: &str, name: &str) -> String {
    format!("{blend_rel_path}#{kind}/{name}")
}

fn format_vec(values: &[f64]) -> String {
    values
        .iter()
        .map(|value| format!("{value:.3}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Join a name list for content text, capped so a 10,000-bone rig or a
/// huge collection cannot bloat one document.
fn format_list(items: &[String]) -> String {
    const CAP: usize = 40;
    if items.len() <= CAP {
        items.join(", ")
    } else {
        format!(
            "{}, and {} more",
            items[..CAP].join(", "),
            items.len() - CAP
        )
    }
}

fn push_list_line(lines: &mut Vec<String>, label: &str, items: &[String]) {
    if !items.is_empty() {
        lines.push(format!("{label}: {}.", format_list(items)));
    }
}

/// Split a Blender data-block name into searchable words. Artists name
/// assets in camelCase and snake_case (`OrnamentGold`, `UT-UV_color_fade`),
/// which index as single tokens, so a query for "gold ornament" would miss
/// the material entirely. Returns the spaced lowercase form when it adds
/// words the raw name does not already carry.
fn spaced_name(name: &str) -> Option<String> {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = name.chars().collect();
    for (index, ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if let Some(prev) = current.chars().last() {
            let next_is_lower = chars
                .get(index + 1)
                .is_some_and(|next| next.is_lowercase());
            let boundary = (prev.is_lowercase() && ch.is_uppercase())
                || (prev.is_uppercase() && ch.is_uppercase() && next_is_lower)
                || (prev.is_alphabetic() && ch.is_numeric())
                || (prev.is_numeric() && ch.is_alphabetic());
            if boundary {
                words.push(std::mem::take(&mut current));
            }
        }
        current.push(*ch);
    }
    if !current.is_empty() {
        words.push(current);
    }
    let spaced = words
        .iter()
        .map(|word| word.to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    (spaced.contains(' ') && spaced != name.to_lowercase()).then_some(spaced)
}

/// One document under construction.
struct Block {
    kind: String,
    name: String,
    lines: Vec<String>,
    collection: Option<String>,
    filters: Vec<(String, String)>,
    links: Vec<(String, String)>,
}

impl Block {
    fn new(kind: &str, name: &str, headline: String) -> Self {
        let mut lines = vec![headline];
        if let Some(spaced) = spaced_name(name) {
            lines.push(format!("Name words: {spaced}."));
        }
        Block {
            kind: kind.to_string(),
            name: name.to_string(),
            lines,
            collection: None,
            filters: Vec::new(),
            links: Vec::new(),
        }
    }

    fn link(&mut self, kind: &str, name: &str) {
        self.links.push((kind.to_string(), name.to_string()));
    }

    fn link_all(&mut self, kind: &str, names: &[String]) {
        for name in names {
            self.link(kind, name);
        }
    }

    /// Fold in the common fields: summary, asset metadata, linked-library
    /// origin, and catalog membership (content, filters, and links).
    fn apply_common(&mut self, common: &Common) {
        if let Some(summary) = &common.summary {
            if !summary.trim().is_empty() {
                self.lines.push(summary.clone());
            }
        }
        if let Some(description) = &common.asset_description {
            if !description.trim().is_empty() {
                self.lines.push(format!("Asset description: {description}"));
            }
        }
        push_list_line(&mut self.lines, "Asset tags", &common.asset_tags);
        if let Some(catalog) = &common.catalog_path {
            let mut line = format!("Asset catalog: {catalog}");
            if let Some(uuid) = &common.catalog_uuid {
                line.push_str(&format!(" ({uuid})"));
            }
            self.lines.push(format!("{line}."));
            self.filters.push(("catalog".to_string(), catalog.clone()));
            self.link("catalog", catalog);
        } else if let Some(uuid) = &common.catalog_uuid {
            self.lines.push(format!("Asset catalog UUID: {uuid}."));
        }
        if let Some(library) = &common.library {
            let mut line = format!("Linked from library {library}");
            if let Some(filepath) = &common.library_filepath {
                if filepath != library {
                    line.push_str(&format!(" ({filepath})"));
                }
            }
            self.lines.push(format!("{line}."));
            self.filters.push(("library".to_string(), library.clone()));
            self.link("library", library);
        }
    }

    /// Fold in a node-tree summary: counts by node type, named nodes, and
    /// links to the images and nested node groups the tree uses.
    fn apply_nodes(&mut self, nodes: &NodeSummary) {
        if !nodes.node_counts.is_empty() {
            let mut counts: Vec<(&String, &u64)> = nodes.node_counts.iter().collect();
            counts.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            let parts: Vec<String> = counts
                .iter()
                .map(|(node_type, count)| format!("{node_type} x{count}"))
                .collect();
            self.lines.push(format!("Nodes: {}.", parts.join(", ")));
        }
        if !nodes.named_nodes.is_empty() {
            let parts: Vec<String> = nodes
                .named_nodes
                .iter()
                .take(40)
                .map(|node| match (&node.node_type, &node.label) {
                    (Some(node_type), Some(label)) if !label.is_empty() => {
                        format!("{} ({node_type}, \"{label}\")", node.name)
                    }
                    (Some(node_type), _) => format!("{} ({node_type})", node.name),
                    _ => node.name.clone(),
                })
                .collect();
            let mut line = format!("Named nodes: {}", parts.join(", "));
            if nodes.named_nodes.len() > 40 {
                line.push_str(&format!(", and {} more", nodes.named_nodes.len() - 40));
            }
            self.lines.push(format!("{line}."));
        }
        push_list_line(&mut self.lines, "Images used", &nodes.images);
        self.link_all("image", &nodes.images);
        push_list_line(&mut self.lines, "Node groups used", &nodes.node_groups);
        self.link_all("node_group", &nodes.node_groups);
    }
}

fn render_line(render: &DumpRender) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(engine) = &render.engine {
        parts.push(format!("engine {engine}"));
    }
    if let Some(resolution) = &render.resolution {
        if resolution.len() == 2 {
            parts.push(format!("resolution {}x{}", resolution[0], resolution[1]));
        }
    }
    if let Some(fps) = render.fps {
        parts.push(format!("{fps} fps"));
    }
    if let Some(samples) = render.samples {
        parts.push(format!("{samples} samples"));
    }
    (!parts.is_empty()).then(|| format!("Render settings: {}.", parts.join(", ")))
}

/// Data-block kind for an object's data, from the dump when stated, else
/// mapped from the Blender object type.
fn data_kind(object: &DumpObject) -> Option<String> {
    if let Some(kind) = &object.data_kind {
        return Some(kind.clone());
    }
    let kind = match object.object_type.as_deref() {
        Some("MESH") => "mesh",
        Some("CURVE") | Some("FONT") | Some("SURFACE") => "curve",
        Some("META") => "metaball",
        Some("ARMATURE") => "armature",
        Some("LIGHT") => "light",
        Some("CAMERA") => "camera",
        Some("LATTICE") => "lattice",
        Some("VOLUME") => "volume",
        Some("GPENCIL") | Some("GREASEPENCIL") => "grease_pencil",
        Some("POINTCLOUD") => "point_cloud",
        Some("SPEAKER") => "speaker",
        Some("LIGHT_PROBE") => "light_probe",
        _ => return None,
    };
    Some(kind.to_string())
}

/// Build the document blocks for one parsed dump.
fn dump_blocks(dump: &SceneDump, file_name: &str) -> Vec<Block> {
    let scene_name = dump
        .scene
        .clone()
        .or_else(|| dump.scenes.first().map(|scene| scene.name.clone()))
        .unwrap_or_else(|| "Scene".to_string());
    let mut blocks: Vec<Block> = Vec::new();
    let headline = |kind_label: &str, name: &str| {
        format!("Blender {kind_label} {name} in {file_name}, scene {scene_name}.")
    };

    // Scene documents. The scenes array wins; the legacy scene + render
    // pair stands in when it is absent.
    let inventory = format!(
        "{} objects, {} materials, {} collections, {} node groups, {} images, {} actions",
        dump.objects.len(),
        dump.materials.len(),
        dump.collections.len(),
        dump.node_groups.len(),
        dump.images.len(),
        dump.actions.len()
    );
    if dump.scenes.is_empty() {
        let mut block = Block::new(
            "scene",
            &scene_name,
            format!("Blender scene {scene_name} in {file_name}: {inventory}."),
        );
        if let Some(line) = dump.render.as_ref().and_then(render_line) {
            block.lines.push(line);
        }
        blocks.push(block);
    } else {
        for scene in &dump.scenes {
            let mut block = Block::new(
                "scene",
                &scene.name,
                format!("Blender scene {} in {file_name}: {inventory}.", scene.name),
            );
            if let Some(world) = &scene.world {
                block.lines.push(format!("World: {world}."));
                block.link("world", world);
            }
            if let Some(camera) = &scene.camera {
                block.lines.push(format!("Active camera: {camera}."));
                block.link("object", camera);
            }
            if let Some(range) = &scene.frame_range {
                if range.len() == 2 {
                    block
                        .lines
                        .push(format!("Frame range: {} to {}.", range[0], range[1]));
                }
            }
            push_list_line(
                &mut block.lines,
                "Sequencer strips",
                &scene.sequencer_strips,
            );
            let render = scene.render.as_ref().or(dump.render.as_ref());
            if let Some(line) = render.and_then(render_line) {
                block.lines.push(line);
            }
            block.apply_common(&scene.common);
            blocks.push(block);
        }
    }

    for layer in &dump.view_layers {
        let mut block = Block::new(
            "view_layer",
            &layer.name,
            headline("view layer", &layer.name),
        );
        if let Some(scene) = &layer.scene {
            block.lines.push(format!("Scene: {scene}."));
            block.link("scene", scene);
        }
        push_list_line(
            &mut block.lines,
            "Enabled collections",
            &layer.enabled_collections,
        );
        block.link_all("collection", &layer.enabled_collections);
        push_list_line(
            &mut block.lines,
            "Excluded collections",
            &layer.excluded_collections,
        );
        if let Some(active) = &layer.active_object {
            block.lines.push(format!("Active object: {active}."));
            block.link("object", active);
        }
        block.apply_common(&layer.common);
        blocks.push(block);
    }

    for world in &dump.worlds {
        let mut block = Block::new("world", &world.name, headline("world", &world.name));
        let mut parts = Vec::new();
        if let Some(color) = &world.color {
            parts.push(format!("color {}", format_vec(color)));
        }
        if let Some(use_nodes) = world.use_nodes {
            parts.push(if use_nodes { "node-based" } else { "no nodes" }.to_string());
        }
        if !parts.is_empty() {
            block
                .lines
                .push(format!("Properties: {}.", parts.join(", ")));
        }
        if let Some(texture) = &world.environment_texture {
            block
                .lines
                .push(format!("Environment texture (HDRI): {texture}."));
            block.link("image", texture);
        }
        block.apply_nodes(&world.nodes);
        block.apply_common(&world.common);
        blocks.push(block);
    }

    if let Some(compositor) = &dump.compositor {
        let name = compositor
            .name
            .clone()
            .unwrap_or_else(|| "Compositor".to_string());
        let mut block = Block::new("compositor", &name, headline("compositor", &name));
        if let Some(scene) = &compositor.scene {
            block.lines.push(format!("Scene: {scene}."));
            block.link("scene", scene);
        }
        block.apply_nodes(&compositor.nodes);
        block.apply_common(&compositor.common);
        blocks.push(block);
    }

    for object in &dump.objects {
        let kind = object
            .object_type
            .as_deref()
            .unwrap_or("object")
            .to_lowercase();
        let mut block = Block::new(
            "object",
            &object.name,
            format!(
                "Blender object {} ({}) in {file_name}, scene {scene_name}.",
                object.name, kind
            ),
        );
        block.collection = object.collections.first().cloned();
        if let Some(data_name) = &object.data_name {
            if let Some(kind) = data_kind(object) {
                block.lines.push(format!("Data: {kind} {data_name}."));
                block.link(&kind, data_name);
            }
        }
        push_list_line(&mut block.lines, "Collections", &object.collections);
        block.link_all("collection", &object.collections);
        push_list_line(&mut block.lines, "Materials", &object.materials);
        block.link_all("material", &object.materials);
        if !object.modifier_details.is_empty() {
            let parts: Vec<String> = object
                .modifier_details
                .iter()
                .map(|modifier| match &modifier.modifier_type {
                    Some(modifier_type) => format!("{} ({modifier_type})", modifier.name),
                    None => modifier.name.clone(),
                })
                .collect();
            block
                .lines
                .push(format!("Modifiers: {}.", parts.join(", ")));
            for modifier in &object.modifier_details {
                if let Some(group) = &modifier.node_group {
                    block.link("node_group", group);
                }
            }
        } else {
            push_list_line(&mut block.lines, "Modifiers", &object.modifiers);
        }
        if !object.constraints.is_empty() {
            let parts: Vec<String> = object
                .constraints
                .iter()
                .map(|constraint| match &constraint.kind {
                    Some(kind) => format!("{} ({kind})", constraint.name),
                    None => constraint.name.clone(),
                })
                .collect();
            block
                .lines
                .push(format!("Constraints: {}.", parts.join(", ")));
        }
        push_list_line(&mut block.lines, "Vertex groups", &object.vertex_groups);
        push_list_line(&mut block.lines, "Shape keys", &object.shape_keys);
        push_list_line(
            &mut block.lines,
            "Particle systems",
            &object.particle_systems,
        );
        if let Some(action) = &object.action {
            block.lines.push(format!("Action: {action}."));
            block.link("action", action);
        }
        if let Some(parent) = &object.parent {
            block.lines.push(format!("Parent object: {parent}."));
            block.link("object", parent);
        }
        if let Some(location) = &object.location {
            block
                .lines
                .push(format!("Location: {}.", format_vec(location)));
        }
        if let Some(dimensions) = &object.dimensions {
            block
                .lines
                .push(format!("Dimensions: {}.", format_vec(dimensions)));
        }
        push_list_line(&mut block.lines, "Custom properties", &object.properties);
        block.apply_common(&object.common);
        blocks.push(block);
    }

    for mesh in &dump.meshes {
        let mut block = Block::new("mesh", &mesh.name, headline("mesh", &mesh.name));
        let mut parts = Vec::new();
        if let Some(vertices) = mesh.vertices {
            parts.push(format!("{vertices} vertices"));
        }
        if let Some(edges) = mesh.edges {
            parts.push(format!("{edges} edges"));
        }
        if let Some(polygons) = mesh.polygons {
            parts.push(format!("{polygons} polygons"));
        }
        if !parts.is_empty() {
            block.lines.push(format!("Geometry: {}.", parts.join(", ")));
        }
        push_list_line(&mut block.lines, "Materials", &mesh.materials);
        block.link_all("material", &mesh.materials);
        push_list_line(&mut block.lines, "Shape keys", &mesh.shape_keys);
        push_list_line(&mut block.lines, "UV maps", &mesh.uv_maps);
        push_list_line(&mut block.lines, "Attributes", &mesh.attributes);
        block.apply_common(&mesh.common);
        blocks.push(block);
    }

    for curve in &dump.curves {
        let kind = curve
            .curve_type
            .as_deref()
            .unwrap_or("curve")
            .to_lowercase();
        let mut block = Block::new(
            "curve",
            &curve.name,
            format!(
                "Blender curve {} ({}) in {file_name}, scene {scene_name}.",
                curve.name, kind
            ),
        );
        let mut parts = Vec::new();
        if let Some(splines) = curve.splines {
            parts.push(format!("{splines} splines"));
        }
        if let Some(points) = curve.points {
            parts.push(format!("{points} points"));
        }
        if let Some(bevel) = curve.bevel_depth {
            parts.push(format!("bevel depth {bevel:.3}"));
        }
        if let Some(extrude) = curve.extrude {
            parts.push(format!("extrude {extrude:.3}"));
        }
        if !parts.is_empty() {
            block.lines.push(format!("Geometry: {}.", parts.join(", ")));
        }
        if let Some(body) = &curve.body {
            if !body.trim().is_empty() {
                let excerpt: String = body.chars().take(200).collect();
                block.lines.push(format!("Text: {excerpt}"));
            }
        }
        push_list_line(&mut block.lines, "Materials", &curve.materials);
        block.link_all("material", &curve.materials);
        push_list_line(&mut block.lines, "Shape keys", &curve.shape_keys);
        block.apply_common(&curve.common);
        blocks.push(block);
    }

    for metaball in &dump.metaballs {
        let mut block = Block::new(
            "metaball",
            &metaball.name,
            headline("metaball", &metaball.name),
        );
        let mut parts = Vec::new();
        if let Some(elements) = metaball.elements {
            parts.push(format!("{elements} elements"));
        }
        if let Some(resolution) = metaball.resolution {
            parts.push(format!("resolution {resolution:.3}"));
        }
        if !parts.is_empty() {
            block.lines.push(format!("Geometry: {}.", parts.join(", ")));
        }
        push_list_line(&mut block.lines, "Materials", &metaball.materials);
        block.link_all("material", &metaball.materials);
        block.apply_common(&metaball.common);
        blocks.push(block);
    }

    for armature in &dump.armatures {
        let mut block = Block::new(
            "armature",
            &armature.name,
            headline("armature (rig)", &armature.name),
        );
        let bone_count = armature.bone_count.unwrap_or(armature.bones.len() as u64);
        if bone_count > 0 {
            block.lines.push(format!("{bone_count} bones."));
        }
        push_list_line(&mut block.lines, "Bones", &armature.bones);
        if let Some(pose) = &armature.pose_position {
            block.lines.push(format!("Pose position: {pose}."));
        }
        push_list_line(&mut block.lines, "Used by objects", &armature.objects);
        block.link_all("object", &armature.objects);
        block.apply_common(&armature.common);
        blocks.push(block);
    }

    for action in &dump.actions {
        let label = if action.pose_asset == Some(true) {
            "action (pose asset)"
        } else {
            "action"
        };
        let mut block = Block::new("action", &action.name, headline(label, &action.name));
        if let Some(range) = &action.frame_range {
            if range.len() == 2 {
                block
                    .lines
                    .push(format!("Frame range: {} to {}.", range[0], range[1]));
            }
        }
        if let Some(fcurves) = action.fcurve_count {
            block.lines.push(format!("{fcurves} F-curves."));
        }
        push_list_line(&mut block.lines, "Pose markers", &action.markers);
        push_list_line(&mut block.lines, "Used by objects", &action.users);
        block.link_all("object", &action.users);
        block.apply_common(&action.common);
        blocks.push(block);
    }

    for material in &dump.materials {
        let mut block = Block::new(
            "material",
            &material.name,
            headline("material", &material.name),
        );
        let mut parts = Vec::new();
        if let Some(color) = &material.base_color {
            parts.push(format!("base color {}", format_vec(color)));
        }
        if let Some(metallic) = material.metallic {
            parts.push(format!("metallic {metallic:.3}"));
        }
        if let Some(roughness) = material.roughness {
            parts.push(format!("roughness {roughness:.3}"));
        }
        if let Some(use_nodes) = material.use_nodes {
            parts.push(if use_nodes { "node-based" } else { "no nodes" }.to_string());
        }
        if !parts.is_empty() {
            block
                .lines
                .push(format!("Properties: {}.", parts.join(", ")));
        }
        let users: Vec<String> = dump
            .objects
            .iter()
            .filter(|object| object.materials.iter().any(|name| name == &material.name))
            .map(|object| object.name.clone())
            .collect();
        push_list_line(&mut block.lines, "Used by", &users);
        block.apply_nodes(&material.nodes);
        block.apply_common(&material.common);
        blocks.push(block);
    }

    for collection in &dump.collections {
        let mut block = Block::new(
            "collection",
            &collection.name,
            headline("collection", &collection.name),
        );
        block.collection = Some(collection.name.clone());
        if let Some(parent) = &collection.parent {
            block.lines.push(format!("Parent collection: {parent}."));
            block.link("collection", parent);
        }
        push_list_line(&mut block.lines, "Child collections", &collection.children);
        block.link_all("collection", &collection.children);
        push_list_line(&mut block.lines, "Objects", &collection.objects);
        block.apply_common(&collection.common);
        blocks.push(block);
    }

    for group in &dump.node_groups {
        let kind = group.group_type.as_deref().unwrap_or("node").to_lowercase();
        let mut block = Block::new(
            "node_group",
            &group.name,
            format!(
                "Blender node group {} ({}) in {file_name}, scene {scene_name}.",
                group.name, kind
            ),
        );
        push_list_line(&mut block.lines, "Inputs", &group.inputs);
        push_list_line(&mut block.lines, "Outputs", &group.outputs);
        block.apply_nodes(&group.nodes);
        block.apply_common(&group.common);
        blocks.push(block);
    }

    for image in &dump.images {
        let mut block = Block::new("image", &image.name, headline("image", &image.name));
        let mut parts = Vec::new();
        if let Some(filepath) = &image.filepath {
            parts.push(format!("file {filepath}"));
        }
        if let Some(size) = &image.size {
            if size.len() == 2 && size[0] > 0 {
                parts.push(format!("{}x{} pixels", size[0], size[1]));
            }
        }
        if let Some(colorspace) = &image.colorspace {
            parts.push(format!("color space {colorspace}"));
        }
        if let Some(source) = &image.source {
            parts.push(format!("source {source}"));
        }
        if let Some(alpha) = &image.alpha_mode {
            parts.push(format!("alpha {alpha}"));
        }
        match image.packed {
            Some(true) => parts.push("packed into the .blend".to_string()),
            Some(false) => parts.push("external file".to_string()),
            None => {}
        }
        if !parts.is_empty() {
            block
                .lines
                .push(format!("Properties: {}.", parts.join(", ")));
        }
        push_list_line(
            &mut block.lines,
            "Used by materials",
            &image.used_by_materials,
        );
        block.link_all("material", &image.used_by_materials);
        push_list_line(&mut block.lines, "Used by worlds", &image.used_by_worlds);
        block.link_all("world", &image.used_by_worlds);
        block.apply_common(&image.common);
        blocks.push(block);
    }

    for texture in &dump.textures {
        let kind = texture
            .texture_type
            .as_deref()
            .unwrap_or("texture")
            .to_lowercase();
        let mut block = Block::new(
            "texture",
            &texture.name,
            format!(
                "Blender texture {} ({}) in {file_name}, scene {scene_name}.",
                texture.name, kind
            ),
        );
        if let Some(image) = &texture.image {
            block.lines.push(format!("Image: {image}."));
            block.link("image", image);
        }
        block.apply_nodes(&texture.nodes);
        block.apply_common(&texture.common);
        blocks.push(block);
    }

    for particles in &dump.particle_systems {
        let kind = particles
            .particle_type
            .as_deref()
            .unwrap_or("particle")
            .to_lowercase();
        let mut block = Block::new(
            "particle_system",
            &particles.name,
            format!(
                "Blender particle system {} ({}) in {file_name}, scene {scene_name}.",
                particles.name, kind
            ),
        );
        let mut parts = Vec::new();
        if let Some(count) = particles.count {
            parts.push(format!("{count} particles"));
        }
        if let Some(emit) = &particles.emit_from {
            parts.push(format!("emit from {emit}"));
        }
        if let Some(physics) = &particles.physics_type {
            parts.push(format!("physics {physics}"));
        }
        if let Some(length) = particles.hair_length {
            parts.push(format!("hair length {length:.3}"));
        }
        if let Some(render) = &particles.render_type {
            parts.push(format!("render as {render}"));
        }
        if !parts.is_empty() {
            block.lines.push(format!("Settings: {}.", parts.join(", ")));
        }
        push_list_line(&mut block.lines, "System names", &particles.system_names);
        push_list_line(&mut block.lines, "Host objects", &particles.hosts);
        block.link_all("object", &particles.hosts);
        block.apply_common(&particles.common);
        blocks.push(block);
    }

    for simulation in &dump.simulations {
        let kind = simulation
            .simulation_type
            .as_deref()
            .unwrap_or("simulation")
            .to_lowercase();
        let mut block = Block::new(
            "simulation",
            &simulation.name,
            format!(
                "Blender simulation {} ({}) in {file_name}, scene {scene_name}.",
                simulation.name, kind
            ),
        );
        if let Some(host) = &simulation.host {
            block.lines.push(format!("Host object: {host}."));
            block.link("object", host);
        }
        if let Some(settings) = &simulation.settings {
            if !settings.trim().is_empty() {
                block.lines.push(format!("Settings: {settings}"));
            }
        }
        block.apply_common(&simulation.common);
        blocks.push(block);
    }

    for light in &dump.lights {
        let kind = light
            .light_type
            .as_deref()
            .unwrap_or("light")
            .to_lowercase();
        let mut block = Block::new(
            "light",
            &light.name,
            format!(
                "Blender light {} ({}) in {file_name}, scene {scene_name}.",
                light.name, kind
            ),
        );
        let mut parts = Vec::new();
        if let Some(energy) = light.energy {
            parts.push(format!("energy {energy:.3}"));
        }
        if let Some(color) = &light.color {
            parts.push(format!("color {}", format_vec(color)));
        }
        if let Some(shape) = &light.shape {
            parts.push(format!("shape {shape}"));
        }
        if let Some(size) = light.size {
            parts.push(format!("size {size:.3}"));
        }
        if !parts.is_empty() {
            block
                .lines
                .push(format!("Properties: {}.", parts.join(", ")));
        }
        push_list_line(&mut block.lines, "Used by objects", &light.users);
        block.link_all("object", &light.users);
        block.apply_common(&light.common);
        blocks.push(block);
    }

    for camera in &dump.cameras {
        let kind = camera
            .camera_type
            .as_deref()
            .unwrap_or("camera")
            .to_lowercase();
        let mut block = Block::new(
            "camera",
            &camera.name,
            format!(
                "Blender camera {} ({}) in {file_name}, scene {scene_name}.",
                camera.name, kind
            ),
        );
        let mut parts = Vec::new();
        if let Some(lens) = camera.lens {
            parts.push(format!("focal length {lens:.1}mm"));
        }
        if let Some(sensor) = camera.sensor_width {
            parts.push(format!("sensor width {sensor:.1}mm"));
        }
        if let (Some(start), Some(end)) = (camera.clip_start, camera.clip_end) {
            parts.push(format!("clip {start:.3} to {end:.1}"));
        }
        if !parts.is_empty() {
            block
                .lines
                .push(format!("Properties: {}.", parts.join(", ")));
        }
        push_list_line(&mut block.lines, "Used by objects", &camera.users);
        block.link_all("object", &camera.users);
        block.apply_common(&camera.common);
        blocks.push(block);
    }

    for brush in &dump.brushes {
        let mut block = Block::new("brush", &brush.name, headline("brush", &brush.name));
        let mut parts = Vec::new();
        if let Some(mode) = &brush.mode {
            parts.push(format!("mode {mode}"));
        }
        if let Some(size) = brush.size {
            parts.push(format!("size {size:.1}"));
        }
        if let Some(strength) = brush.strength {
            parts.push(format!("strength {strength:.3}"));
        }
        if !parts.is_empty() {
            block
                .lines
                .push(format!("Properties: {}.", parts.join(", ")));
        }
        if let Some(texture) = &brush.texture {
            block.lines.push(format!("Texture: {texture}."));
            block.link("texture", texture);
        }
        block.apply_common(&brush.common);
        blocks.push(block);
    }

    for font in &dump.fonts {
        let mut block = Block::new("font", &font.name, headline("font", &font.name));
        if let Some(filepath) = &font.filepath {
            block.lines.push(format!("File: {filepath}."));
        }
        if font.packed == Some(true) {
            block.lines.push("Packed into the .blend.".to_string());
        }
        block.apply_common(&font.common);
        blocks.push(block);
    }

    for sound in &dump.sounds {
        let mut block = Block::new("sound", &sound.name, headline("sound", &sound.name));
        if let Some(filepath) = &sound.filepath {
            block.lines.push(format!("File: {filepath}."));
        }
        if let Some(duration) = sound.duration {
            block
                .lines
                .push(format!("Duration: {duration:.2} seconds."));
        }
        if sound.packed == Some(true) {
            block.lines.push("Packed into the .blend.".to_string());
        }
        block.apply_common(&sound.common);
        blocks.push(block);
    }

    for clip in &dump.movie_clips {
        let mut block = Block::new("movie_clip", &clip.name, headline("movie clip", &clip.name));
        let mut parts = Vec::new();
        if let Some(filepath) = &clip.filepath {
            parts.push(format!("file {filepath}"));
        }
        if let Some(size) = &clip.size {
            if size.len() == 2 && size[0] > 0 {
                parts.push(format!("{}x{} pixels", size[0], size[1]));
            }
        }
        if let Some(frames) = clip.frame_duration {
            parts.push(format!("{frames} frames"));
        }
        if let Some(source) = &clip.source {
            parts.push(format!("source {source}"));
        }
        if !parts.is_empty() {
            block
                .lines
                .push(format!("Properties: {}.", parts.join(", ")));
        }
        block.apply_common(&clip.common);
        blocks.push(block);
    }

    for cache in &dump.cache_files {
        let mut block = Block::new(
            "cache_file",
            &cache.name,
            headline("cache file", &cache.name),
        );
        if let Some(filepath) = &cache.filepath {
            block.lines.push(format!("File: {filepath}."));
        }
        if let Some(scale) = cache.scale {
            block.lines.push(format!("Scale: {scale:.3}."));
        }
        if cache.is_sequence == Some(true) {
            block.lines.push("File sequence.".to_string());
        }
        block.apply_common(&cache.common);
        blocks.push(block);
    }

    for text in &dump.text_blocks {
        let mut block = Block::new("text_block", &text.name, headline("text block", &text.name));
        if let Some(lines) = text.lines {
            block.lines.push(format!("{lines} lines."));
        }
        if let Some(excerpt) = &text.excerpt {
            if !excerpt.trim().is_empty() {
                block.lines.push(format!("Starts: {excerpt}"));
            }
        }
        block.apply_common(&text.common);
        blocks.push(block);
    }

    for generic in &dump.data_blocks {
        let label = generic.kind.replace('_', " ");
        let mut block = Block::new(
            &generic.kind,
            &generic.name,
            headline(&label, &generic.name),
        );
        for link in &generic.links {
            block.link(&link.kind, &link.name);
        }
        block.apply_common(&generic.common);
        blocks.push(block);
    }

    // Library documents: the ones the dump lists, plus any library a
    // data-block claims to be linked from that the list missed.
    let mut library_blocks: Vec<Block> = Vec::new();
    let mut known_libraries: HashSet<String> = HashSet::new();
    for library in &dump.libraries {
        known_libraries.insert(library.name.clone());
        let mut block = Block::new(
            "library",
            &library.name,
            format!(
                "Blender linked library {} used by {file_name}.",
                library.name
            ),
        );
        if let Some(filepath) = &library.filepath {
            block.lines.push(format!("File: {filepath}."));
        }
        if !library.data_blocks.is_empty() {
            let names: Vec<String> = library
                .data_blocks
                .iter()
                .map(|entry| format!("{} {}", entry.kind, entry.name))
                .collect();
            push_list_line(&mut block.lines, "Linked data-blocks", &names);
            for entry in &library.data_blocks {
                block.link(&entry.kind, &entry.name);
            }
        }
        block.apply_common(&library.common);
        library_blocks.push(block);
    }
    let claimed_libraries: Vec<(String, Option<String>)> = blocks
        .iter()
        .filter_map(|block| {
            block
                .filters
                .iter()
                .find(|(key, _)| key == "library")
                .map(|(_, name)| name.clone())
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .map(|name| (name, None))
        .collect();
    for (name, _) in claimed_libraries {
        if known_libraries.insert(name.clone()) {
            library_blocks.push(Block::new(
                "library",
                &name,
                format!("Blender linked library {name} used by {file_name}."),
            ));
        }
    }
    blocks.extend(library_blocks);

    // Catalog documents, derived from the assets that claim membership, so
    // "what is in the Props catalog" is itself searchable.
    let mut catalogs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for block in &blocks {
        if let Some((_, catalog)) = block.filters.iter().find(|(key, _)| key == "catalog") {
            catalogs
                .entry(catalog.clone())
                .or_default()
                .push(format!("{} {}", block.kind, block.name));
        }
    }
    for (catalog, assets) in catalogs {
        let mut block = Block::new(
            "catalog",
            &catalog,
            format!("Blender asset catalog {catalog} in {file_name}."),
        );
        block.filters.push(("catalog".to_string(), catalog.clone()));
        push_list_line(&mut block.lines, "Assets", &assets);
        blocks.push(block);
    }

    blocks
}

/// Scan `.blend` files that have a scene dump under `root` into one page per
/// data-block. Byte limits apply to the dumps, not the `.blend` files. A
/// malformed dump skips only its own file.
pub fn build_blender_corpus(
    root: &Path,
    max_bytes: usize,
    max_files: usize,
    max_depth: usize,
    max_total_bytes: usize,
) -> Result<MarkdownCorpus> {
    let mut pages = Vec::new();
    let mut tier0_records = Vec::new();
    let files = scan_files_with_text(
        root,
        max_bytes,
        max_files,
        max_depth,
        max_total_bytes,
        |_, extension| is_blend_extension(extension),
        sidecar_path,
    );
    for file in files {
        let Ok(dump) = serde_json::from_str::<SceneDump>(&file.text) else {
            continue;
        };
        let blend_rel = file.rel_path.clone();
        let file_name = file
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string();
        let timestamp = dump
            .dumped_at
            .as_deref()
            .and_then(crate::temporal::normalize_timestamp);

        for block in dump_blocks(&dump, &file_name) {
            let page = SourcePage {
                path: file.path.display().to_string(),
                rel_path: doc_id(&blend_rel, &block.kind, &block.name),
                concept: concept_key(&blend_rel, &block.kind, &block.name),
                raw_concept: block.name.clone(),
                content: format!("# {}\n\n{}", block.name, block.lines.join("\n")),
                links: block
                    .links
                    .iter()
                    .map(|(target_kind, target_name)| {
                        concept_key(&blend_rel, target_kind, target_name)
                    })
                    .collect::<HashSet<_>>(),
                headings: vec![block.name.clone()],
            };
            let mut record = scanned_file_tier0_record(&file, &page, None);
            // The dump time is the document time; the file mtime is only a
            // fallback for dumps that do not carry one.
            if timestamp.is_some() {
                record.timestamp = timestamp.clone();
            }
            record.doc_length = page.content.len();
            record
                .metadata
                .insert("group_id".to_string(), blend_rel.clone());
            record
                .metadata
                .insert("type".to_string(), block.kind.clone());
            record
                .metadata
                .insert("blend_file".to_string(), blend_rel.clone());
            if let Some(collection) = &block.collection {
                record
                    .metadata
                    .insert("collection".to_string(), collection.clone());
            }
            for (key, value) in &block.filters {
                record.metadata.insert(key.clone(), value.clone());
            }
            record
                .metadata
                .insert("sidecar_path".to_string(), file.text_rel_path.clone());
            tier0_records.push(record);
            pages.push(page);
        }
    }

    Ok(MarkdownCorpus {
        pages,
        tier0_records,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(name: &str) -> Result<PathBuf> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = std::env::temp_dir().join(format!("membrick-blender-{name}-{nanos}"));
        fs::create_dir_all(&root)?;
        Ok(root)
    }

    const CHRISTMAS_DUMP: &str = r#"{
      "schema": "membrick-blender-dump/1",
      "scene": "Christmas",
      "dumped_at": "2026-12-17T19:00:00Z",
      "blend_file": "christmas.blend",
      "objects": [
        {"name": "Tree", "type": "MESH", "collections": ["Holiday"],
         "materials": ["PineGreen"], "modifiers": ["Subdivision"],
         "location": [0.0, 0.0, 1.2], "dimensions": [1.8, 1.8, 3.4]},
        {"name": "OrnamentBall", "type": "MESH", "collections": ["Holiday"],
         "materials": ["OrnamentRed"]},
        {"name": "Star", "type": "MESH", "collections": ["Holiday"],
         "materials": ["StarGold"], "parent": "Tree"},
        {"name": "Fireplace", "type": "MESH", "collections": ["Room"],
         "materials": ["Brick"]}
      ],
      "materials": [
        {"name": "PineGreen", "use_nodes": true,
         "base_color": [0.02, 0.2, 0.05, 1.0], "roughness": 0.8},
        {"name": "OrnamentRed", "use_nodes": true,
         "base_color": [0.6, 0.02, 0.02, 1.0], "metallic": 0.9,
         "roughness": 0.25, "summary": "deep red and gold, no silver"},
        {"name": "StarGold", "metallic": 1.0, "roughness": 0.15},
        {"name": "Brick", "roughness": 0.95}
      ],
      "collections": [
        {"name": "Holiday", "parent": null,
         "objects": ["Tree", "OrnamentBall", "Star"]},
        {"name": "Room", "parent": null, "objects": ["Fireplace"]}
      ],
      "node_groups": [
        {"name": "SnowScatter", "type": "GEOMETRY"}
      ],
      "render": {"engine": "CYCLES", "resolution": [1920, 1080],
                 "fps": 24, "samples": 128}
    }"#;

    #[test]
    fn spaced_name_splits_camel_snake_and_digits() {
        assert_eq!(
            spaced_name("OrnamentGold").as_deref(),
            Some("ornament gold")
        );
        assert_eq!(
            spaced_name("ScratchedMetal").as_deref(),
            Some("scratched metal")
        );
        assert_eq!(
            spaced_name("UT-UV_color_fade").as_deref(),
            Some("ut uv color fade")
        );
        assert_eq!(spaced_name("Branch1.043").as_deref(), Some("branch 1 043"));
        assert_eq!(spaced_name("Star"), None);
        assert_eq!(spaced_name("grass"), None);
    }

    fn write_christmas(root: &Path) -> Result<()> {
        fs::write(
            root.join("christmas.blend"),
            [0x42, 0x4C, 0x45, 0x4E, 0x44, 0x45, 0x52],
        )?;
        fs::write(root.join("christmas.blend.json"), CHRISTMAS_DUMP)?;
        Ok(())
    }

    fn ingest(root: &Path) -> Result<Vec<SourceDocument>> {
        BlenderAdapter.ingest(&AdapterInput {
            root,
            max_bytes: 1 << 20,
            max_files: 100,
            max_depth: 10,
            max_total_bytes: 1 << 20,
        })
    }

    #[test]
    fn blend_extensions_match_case_insensitively() {
        assert!(is_blend_extension("blend"));
        assert!(is_blend_extension("BLEND"));
        assert!(!is_blend_extension("json"));
        assert!(is_blend_sidecar_path(Path::new(
            "scenes/christmas.blend.json"
        )));
        assert!(is_blend_sidecar_path(Path::new("CHRISTMAS.BLEND.JSON")));
        assert!(!is_blend_sidecar_path(Path::new("christmas.json")));
        assert!(!is_blend_sidecar_path(Path::new("christmas.blend")));
    }

    #[test]
    fn a_scene_dump_becomes_one_document_per_data_block() -> Result<()> {
        let root = temp_root("christmas")?;
        write_christmas(&root)?;
        let documents = ingest(&root);
        fs::remove_dir_all(&root)?;
        let documents = documents?;

        // 1 scene + 4 objects + 4 materials + 2 collections + 1 node group.
        assert_eq!(documents.len(), 12);

        let tree = documents
            .iter()
            .find(|doc| doc.doc_id == "christmas.blend#object/Tree")
            .expect("tree document");
        assert_eq!(tree.source, tree.doc_id);
        assert_eq!(tree.group_id.as_deref(), Some("christmas.blend"));
        assert_eq!(tree.concept, "Tree");
        assert_eq!(tree.filters.get("type").map(String::as_str), Some("object"));
        assert_eq!(
            tree.filters.get("blend_file").map(String::as_str),
            Some("christmas.blend")
        );
        assert_eq!(
            tree.filters.get("collection").map(String::as_str),
            Some("Holiday")
        );
        assert!(tree.content.contains("Blender object Tree (mesh)"));
        assert!(tree.content.contains("Materials: PineGreen."));
        assert!(tree.content.contains("Modifiers: Subdivision."));
        assert!(tree
            .timestamp
            .as_deref()
            .is_some_and(|ts| ts.starts_with("2026-12-17")));
        // Links resolve to document ids: its material and its collection.
        assert!(tree
            .links
            .contains(&"christmas.blend#material/PineGreen".to_string()));
        assert!(tree
            .links
            .contains(&"christmas.blend#collection/Holiday".to_string()));

        let red = documents
            .iter()
            .find(|doc| doc.doc_id == "christmas.blend#material/OrnamentRed")
            .expect("material document");
        assert_eq!(
            red.filters.get("type").map(String::as_str),
            Some("material")
        );
        assert!(red.content.contains("deep red and gold, no silver"));
        assert!(red.content.contains("Used by: OrnamentBall."));

        let scene = documents
            .iter()
            .find(|doc| doc.doc_id == "christmas.blend#scene/Christmas")
            .expect("scene document");
        assert!(scene.content.contains("Render settings: engine CYCLES"));
        assert!(scene.content.contains("1920x1080"));

        let star = documents
            .iter()
            .find(|doc| doc.doc_id == "christmas.blend#object/Star")
            .expect("star document");
        assert!(star
            .links
            .contains(&"christmas.blend#object/Tree".to_string()));
        Ok(())
    }

    #[test]
    fn doc_ids_are_stable_across_reingests() -> Result<()> {
        let root = temp_root("stable")?;
        write_christmas(&root)?;
        let first = ingest(&root)?;
        let second = ingest(&root);
        fs::remove_dir_all(&root)?;
        let second = second?;
        let mut first_ids: Vec<_> = first.iter().map(|doc| doc.doc_id.clone()).collect();
        let mut second_ids: Vec<_> = second.iter().map(|doc| doc.doc_id.clone()).collect();
        first_ids.sort();
        second_ids.sort();
        assert_eq!(first_ids, second_ids);
        Ok(())
    }

    #[test]
    fn a_blend_without_a_dump_is_skipped() -> Result<()> {
        let root = temp_root("no-dump")?;
        fs::write(root.join("lonely.blend"), [0x42, 0x4C])?;
        let documents = ingest(&root);
        fs::remove_dir_all(&root)?;
        assert!(documents?.is_empty());
        Ok(())
    }

    #[test]
    fn a_malformed_dump_skips_only_its_own_file() -> Result<()> {
        let root = temp_root("malformed")?;
        write_christmas(&root)?;
        fs::write(root.join("broken.blend"), [0x42, 0x4C])?;
        fs::write(root.join("broken.blend.json"), "{not json")?;
        let documents = ingest(&root);
        fs::remove_dir_all(&root)?;
        let documents = documents?;
        assert_eq!(documents.len(), 12);
        assert!(documents
            .iter()
            .all(|doc| doc.group_id.as_deref() == Some("christmas.blend")));
        Ok(())
    }

    #[test]
    fn a_minimal_dump_with_unknown_fields_still_ingests() -> Result<()> {
        let root = temp_root("minimal")?;
        fs::write(root.join("bare.blend"), [0x42, 0x4C])?;
        fs::write(
            root.join("bare.blend.json"),
            r#"{"future_field": true,
                "objects": [{"name": "Cube", "brand_new": [1, 2]}]}"#,
        )?;
        let documents = ingest(&root);
        fs::remove_dir_all(&root)?;
        let documents = documents?;
        // Scene document plus the one object; no timestamp in the dump, so
        // the file modification time stands in.
        assert_eq!(documents.len(), 2);
        let cube = documents
            .iter()
            .find(|doc| doc.doc_id == "bare.blend#object/Cube")
            .expect("cube document");
        assert!(cube.content.contains("Blender object Cube (object)"));
        assert!(cube.timestamp.is_some());
        Ok(())
    }

    const RICH_DUMP: &str = r#"{
      "schema": "membrick-blender-dump/1",
      "scene": "Christmas",
      "dumped_at": "2026-12-17T20:00:00Z",
      "blend_file": "rich.blend",
      "scenes": [{"name": "Christmas", "world": "World", "camera": "Cam",
                  "frame_range": [1, 250],
                  "sequencer_strips": ["Intro (MOVIE)"],
                  "render": {"engine": "CYCLES", "resolution": [1920, 1080],
                             "fps": 24, "samples": 128}}],
      "view_layers": [{"name": "ViewLayer", "scene": "Christmas",
                       "enabled_collections": ["Holiday"],
                       "excluded_collections": ["Hidden"],
                       "active_object": "Tree"}],
      "worlds": [{"name": "World", "use_nodes": true,
                  "environment_texture": "hdri.exr",
                  "images": ["hdri.exr"],
                  "node_counts": {"TEX_ENVIRONMENT": 1, "BACKGROUND": 1}}],
      "compositor": {"name": "Compositor", "scene": "Christmas",
                     "node_counts": {"R_LAYERS": 1, "GLARE": 1},
                     "named_nodes": [{"name": "Glow", "type": "GLARE",
                                      "label": "star glow"}]},
      "objects": [
        {"name": "Tree", "type": "MESH", "data_name": "TreeMesh",
         "data_kind": "mesh", "collections": ["Holiday"],
         "materials": ["OrnamentRed"],
         "modifier_details": [{"name": "Snow", "type": "NODES",
                               "node_group": "SnowScatter"}],
         "vertex_groups": ["Trunk"], "shape_keys": ["Basis", "Sway"],
         "properties": ["holiday_card"]},
        {"name": "Hero", "type": "ARMATURE", "data_name": "Rig",
         "data_kind": "armature", "action": "Wave"},
        {"name": "Key", "type": "LIGHT", "data_name": "KeyLight",
         "data_kind": "light"},
        {"name": "Cam", "type": "CAMERA", "data_name": "CamData",
         "data_kind": "camera"},
        {"name": "Emitter", "type": "MESH", "data_name": "TreeMesh",
         "data_kind": "mesh", "particle_systems": ["Snowfall"]}
      ],
      "meshes": [{"name": "TreeMesh", "vertices": 12000, "edges": 11000,
                  "polygons": 10000, "materials": ["OrnamentRed"],
                  "shape_keys": ["Basis", "Sway"], "uv_maps": ["UVMap"],
                  "attributes": ["position", "snow_mask"]}],
      "curves": [{"name": "Garland", "type": "CURVE", "splines": 3,
                  "points": 90, "bevel_depth": 0.02,
                  "materials": ["OrnamentRed"]},
                 {"name": "SignText", "type": "FONT",
                  "body": "Merry Christmas"}],
      "metaballs": [{"name": "Snowball", "elements": 5, "resolution": 0.1}],
      "armatures": [{"name": "Rig", "bones": ["root", "spine", "head"],
                     "bone_count": 3, "pose_position": "POSE",
                     "objects": ["Hero"]}],
      "actions": [
        {"name": "Wave", "frame_range": [1, 40], "fcurve_count": 12,
         "markers": ["contact"], "users": ["Hero"]},
        {"name": "PoseGift", "frame_range": [1, 1], "fcurve_count": 30,
         "pose_asset": true, "catalog_path": "Poses/Holiday",
         "catalog_uuid": "uuid-pose", "asset_tags": ["pose", "holiday"]}
      ],
      "materials": [{"name": "OrnamentRed", "use_nodes": true,
                     "metallic": 0.9, "roughness": 0.25,
                     "summary": "deep red and gold, no silver",
                     "images": ["ornament_roughness.png"],
                     "node_counts": {"BSDF_PRINCIPLED": 1, "TEX_IMAGE": 1},
                     "library": "assets.blend",
                     "library_filepath": "//assets.blend",
                     "catalog_path": "Props/Ornaments",
                     "catalog_uuid": "uuid-1",
                     "asset_tags": ["holiday"]}],
      "collections": [{"name": "Holiday", "objects": ["Tree"]},
                      {"name": "Hidden", "parent": "Holiday"}],
      "node_groups": [{"name": "SnowScatter", "type": "GEOMETRY",
                       "inputs": ["Density"], "outputs": ["Geometry"],
                       "node_counts": {"DISTRIBUTE_POINTS_ON_FACES": 1},
                       "named_nodes": [{"name": "Distribute",
                                        "type": "DISTRIBUTE_POINTS_ON_FACES",
                                        "label": "snow"}]}],
      "images": [
        {"name": "hdri.exr", "filepath": "//hdri.exr",
         "colorspace": "Linear Rec.709", "size": [2048, 1024],
         "packed": false, "source": "FILE",
         "used_by_worlds": ["World"]},
        {"name": "ornament_roughness.png",
         "filepath": "//textures/ornament_roughness.png",
         "colorspace": "Non-Color", "size": [1024, 1024],
         "packed": true, "used_by_materials": ["OrnamentRed"]}
      ],
      "textures": [{"name": "BrushTex", "type": "IMAGE",
                    "image": "ornament_roughness.png"}],
      "particle_systems": [{"name": "Snowfall", "type": "EMITTER",
                            "count": 5000, "emit_from": "VOLUME",
                            "physics_type": "NEWTON",
                            "hosts": ["Emitter"],
                            "system_names": ["SnowSystem"]}],
      "simulations": [{"name": "Tree Cloth", "type": "cloth",
                       "host": "Tree",
                       "settings": "quality 5, mass 0.3"}],
      "lights": [{"name": "KeyLight", "type": "AREA", "energy": 800.0,
                  "color": [1.0, 0.9, 0.8], "shape": "DISK", "size": 2.0,
                  "users": ["Key"]}],
      "cameras": [{"name": "CamData", "type": "PERSP", "lens": 35.0,
                   "sensor_width": 36.0, "clip_start": 0.1,
                   "clip_end": 100.0, "users": ["Cam"]}],
      "brushes": [{"name": "SnowBrush", "mode": "sculpt", "size": 50.0,
                   "strength": 0.5, "texture": "BrushTex"}],
      "fonts": [{"name": "HolidayFont", "filepath": "//holiday.ttf",
                 "packed": true}],
      "sounds": [{"name": "bells.wav", "filepath": "//bells.wav",
                  "duration": 3.5}],
      "movie_clips": [{"name": "reference.mp4",
                       "filepath": "//reference.mp4",
                       "size": [1280, 720], "frame_duration": 240,
                       "source": "MOVIE"}],
      "cache_files": [{"name": "tree_cache.abc",
                       "filepath": "//tree_cache.abc", "scale": 1.0,
                       "is_sequence": false}],
      "text_blocks": [{"name": "setup.py", "lines": 42,
                       "excerpt": "import bpy"}],
      "libraries": [{"name": "assets.blend", "filepath": "//assets.blend",
                     "data_blocks": [{"kind": "material",
                                      "name": "OrnamentRed"}]}],
      "data_blocks": [
        {"kind": "lattice", "name": "Warp", "summary": "Lattice 3x3x3 points."},
        {"kind": "volume", "name": "Fog", "summary": "Volume grids: density."},
        {"kind": "grease_pencil", "name": "Sketch",
         "summary": "Grease pencil layers: Lines."},
        {"kind": "point_cloud", "name": "Dust",
         "summary": "Point cloud, 900 points."},
        {"kind": "speaker", "name": "Speaker",
         "summary": "Speaker, volume 1.0.",
         "links": [{"kind": "sound", "name": "bells.wav"}]},
        {"kind": "light_probe", "name": "Probe",
         "summary": "Light probe, type SPHERE."},
        {"kind": "mask", "name": "Matte", "summary": "Mask layers: Layer."},
        {"kind": "palette", "name": "HolidayPalette",
         "summary": "Color palette, 8 colors."},
        {"kind": "paint_curve", "name": "Stroke",
         "summary": "Paint curve, 12 points."},
        {"kind": "shape_key", "name": "Key",
         "summary": "Shape keys: Basis, Sway."},
        {"kind": "line_style", "name": "Outline",
         "summary": "Freestyle line style, thickness 2.0."},
        {"kind": "workspace", "name": "Layout"},
        {"kind": "screen", "name": "Layout.001"}
      ]
    }"#;

    #[test]
    fn a_rich_dump_covers_every_asset_kind() -> Result<()> {
        let root = temp_root("rich")?;
        fs::write(root.join("rich.blend"), [0x42, 0x4C])?;
        fs::write(root.join("rich.blend.json"), RICH_DUMP)?;
        let documents = ingest(&root);
        fs::remove_dir_all(&root)?;
        let documents = documents?;

        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for doc in &documents {
            let kind = doc
                .filters
                .get("type")
                .expect("every blender document carries a type filter")
                .clone();
            *counts.entry(kind).or_default() += 1;
            assert_eq!(doc.group_id.as_deref(), Some("rich.blend"));
        }
        let expected: BTreeMap<String, usize> = [
            ("scene", 1),
            ("view_layer", 1),
            ("world", 1),
            ("compositor", 1),
            ("object", 5),
            ("mesh", 1),
            ("curve", 2),
            ("metaball", 1),
            ("armature", 1),
            ("action", 2),
            ("material", 1),
            ("collection", 2),
            ("node_group", 1),
            ("image", 2),
            ("texture", 1),
            ("particle_system", 1),
            ("simulation", 1),
            ("light", 1),
            ("camera", 1),
            ("brush", 1),
            ("font", 1),
            ("sound", 1),
            ("movie_clip", 1),
            ("cache_file", 1),
            ("text_block", 1),
            ("library", 1),
            // Derived from the material and pose-asset catalog claims.
            ("catalog", 2),
            ("lattice", 1),
            ("volume", 1),
            ("grease_pencil", 1),
            ("point_cloud", 1),
            ("speaker", 1),
            ("light_probe", 1),
            ("mask", 1),
            ("palette", 1),
            ("paint_curve", 1),
            ("shape_key", 1),
            ("line_style", 1),
            ("workspace", 1),
            ("screen", 1),
        ]
        .into_iter()
        .map(|(kind, count)| (kind.to_string(), count))
        .collect();
        assert_eq!(counts, expected);
        assert_eq!(documents.len(), expected.values().sum::<usize>());

        let find = |doc_id: &str| {
            documents
                .iter()
                .find(|doc| doc.doc_id == doc_id)
                .unwrap_or_else(|| panic!("missing {doc_id}"))
        };
        let has_link = |doc_id: &str, target: &str| {
            assert!(
                find(doc_id).links.contains(&target.to_string()),
                "{doc_id} should link to {target}, links: {:?}",
                find(doc_id).links
            );
        };

        // Object to its data block, material, node group, and action.
        has_link("rich.blend#object/Tree", "rich.blend#mesh/TreeMesh");
        has_link("rich.blend#object/Tree", "rich.blend#material/OrnamentRed");
        has_link(
            "rich.blend#object/Tree",
            "rich.blend#node_group/SnowScatter",
        );
        has_link("rich.blend#object/Hero", "rich.blend#armature/Rig");
        has_link("rich.blend#object/Hero", "rich.blend#action/Wave");
        has_link("rich.blend#object/Key", "rich.blend#light/KeyLight");
        has_link("rich.blend#object/Cam", "rich.blend#camera/CamData");
        // Material and world to their images; texture to its image.
        has_link(
            "rich.blend#material/OrnamentRed",
            "rich.blend#image/ornament_roughness.png",
        );
        has_link("rich.blend#world/World", "rich.blend#image/hdri.exr");
        has_link(
            "rich.blend#texture/BrushTex",
            "rich.blend#image/ornament_roughness.png",
        );
        // Action, particles, and simulation back to their objects.
        has_link("rich.blend#action/Wave", "rich.blend#object/Hero");
        has_link(
            "rich.blend#particle_system/Snowfall",
            "rich.blend#object/Emitter",
        );
        has_link("rich.blend#simulation/Tree Cloth", "rich.blend#object/Tree");
        // Linked asset to its library and catalog; library to the asset.
        has_link(
            "rich.blend#material/OrnamentRed",
            "rich.blend#library/assets.blend",
        );
        has_link(
            "rich.blend#material/OrnamentRed",
            "rich.blend#catalog/Props/Ornaments",
        );
        has_link(
            "rich.blend#library/assets.blend",
            "rich.blend#material/OrnamentRed",
        );
        has_link("rich.blend#speaker/Speaker", "rich.blend#sound/bells.wav");

        let material = find("rich.blend#material/OrnamentRed");
        assert_eq!(
            material.filters.get("library").map(String::as_str),
            Some("assets.blend")
        );
        assert_eq!(
            material.filters.get("catalog").map(String::as_str),
            Some("Props/Ornaments")
        );
        assert!(material.content.contains("deep red and gold, no silver"));
        assert!(material.content.contains("BSDF_PRINCIPLED x1"));

        let image = find("rich.blend#image/ornament_roughness.png");
        assert!(image.content.contains("color space Non-Color"));
        assert!(image.content.contains("1024x1024 pixels"));
        assert!(image.content.contains("packed into the .blend"));

        let light = find("rich.blend#light/KeyLight");
        assert!(light.content.contains("energy 800.000"));
        let camera = find("rich.blend#camera/CamData");
        assert!(camera.content.contains("focal length 35.0mm"));
        let mesh = find("rich.blend#mesh/TreeMesh");
        assert!(mesh.content.contains("12000 vertices"));
        assert!(mesh.content.contains("UV maps: UVMap."));
        let pose = find("rich.blend#action/PoseGift");
        assert!(pose.content.contains("pose asset"));
        assert_eq!(
            pose.filters.get("catalog").map(String::as_str),
            Some("Poses/Holiday")
        );
        let catalog = find("rich.blend#catalog/Props/Ornaments");
        assert!(catalog.content.contains("material OrnamentRed"));
        Ok(())
    }
}
