//! Blender source adapter.
//!
//! Membrick does not look inside `.blend` files. A Blender file is indexed
//! through a scene dump next to it: `scene.blend.json`, written by
//! `scripts/blender_dump.py` inside Blender (on save, or headless), by an
//! agent, or by hand. The adapter only reads the dump. A `.blend` without a
//! dump is skipped, like an image without a description, and a malformed
//! dump skips only its own file.
//!
//! One document per Blender data-block (object, material, collection, node
//! group, plus one scene document carrying the render settings), because
//! objects are the unit artists ask about: "which material is the scratched
//! metal" should return the material, not a whole scene file.
//!
//! Document ids are `<blend rel path>#<type>/<name>`, stable across
//! re-ingests so supersession tracks the same object over time. `group_id`
//! is the `.blend` file. Links point from an object to its materials and
//! collections, and from a collection to its parent.
//!
//! # Sidecar schema (`membrick-blender-dump/1`)
//!
//! ```json
//! {
//!   "schema": "membrick-blender-dump/1",
//!   "scene": "Scene",
//!   "dumped_at": "2026-12-17T19:00:00Z",
//!   "blend_file": "christmas.blend",
//!   "objects": [
//!     {"name": "Tree", "type": "MESH", "collections": ["Christmas"],
//!      "materials": ["PineGreen"], "modifiers": ["Subdivision"],
//!      "parent": null, "location": [0.0, 0.0, 1.2],
//!      "dimensions": [1.8, 1.8, 3.4]}
//!   ],
//!   "materials": [
//!     {"name": "OrnamentRed", "use_nodes": true,
//!      "base_color": [0.6, 0.02, 0.02, 1.0], "metallic": 0.9,
//!      "roughness": 0.25, "summary": "deep red, no silver"}
//!   ],
//!   "collections": [
//!     {"name": "Christmas", "parent": null, "objects": ["Tree"]}
//!   ],
//!   "node_groups": [
//!     {"name": "SnowScatter", "type": "GEOMETRY"}
//!   ],
//!   "render": {"engine": "CYCLES", "resolution": [1920, 1080],
//!              "fps": 24, "samples": 128}
//! }
//! ```
//!
//! Every field is optional and unknown fields are ignored, so producers may
//! emit a subset and the schema can grow without breaking older dumps.

use anyhow::Result;
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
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
        let concept_to_doc: std::collections::HashMap<String, String> = corpus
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
                for key in ["type", "blend_file", "collection"] {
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

/// One parsed scene dump. All fields optional; unknown fields ignored.
#[derive(Debug, Default, Deserialize)]
struct SceneDump {
    #[serde(default)]
    scene: Option<String>,
    #[serde(default)]
    dumped_at: Option<String>,
    #[serde(default)]
    objects: Vec<DumpObject>,
    #[serde(default)]
    materials: Vec<DumpMaterial>,
    #[serde(default)]
    collections: Vec<DumpCollection>,
    #[serde(default)]
    node_groups: Vec<DumpNodeGroup>,
    #[serde(default)]
    render: Option<DumpRender>,
}

#[derive(Debug, Default, Deserialize)]
struct DumpObject {
    name: String,
    #[serde(default, rename = "type")]
    object_type: Option<String>,
    #[serde(default)]
    collections: Vec<String>,
    #[serde(default)]
    materials: Vec<String>,
    #[serde(default)]
    modifiers: Vec<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    location: Option<Vec<f64>>,
    #[serde(default)]
    dimensions: Option<Vec<f64>>,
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
    #[serde(default)]
    summary: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct DumpCollection {
    name: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    objects: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct DumpNodeGroup {
    name: String,
    #[serde(default, rename = "type")]
    group_type: Option<String>,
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
        let scene_name = dump.scene.clone().unwrap_or_else(|| "Scene".to_string());
        let timestamp = dump
            .dumped_at
            .as_deref()
            .and_then(crate::temporal::normalize_timestamp);

        // (kind, name, content, collection filter, link targets)
        let mut blocks: Vec<(&str, String, String, Option<String>, Vec<(&str, String)>)> =
            Vec::new();

        // Scene document: render settings and the scene inventory.
        {
            let mut lines = vec![format!(
                "Blender scene {scene_name} in {file_name}: {} objects, {} materials, {} collections, {} node groups.",
                dump.objects.len(),
                dump.materials.len(),
                dump.collections.len(),
                dump.node_groups.len()
            )];
            if let Some(render) = &dump.render {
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
                if !parts.is_empty() {
                    lines.push(format!("Render settings: {}.", parts.join(", ")));
                }
            }
            blocks.push((
                "scene",
                scene_name.clone(),
                lines.join("\n"),
                None,
                Vec::new(),
            ));
        }

        for object in &dump.objects {
            let kind = object
                .object_type
                .as_deref()
                .unwrap_or("object")
                .to_lowercase();
            let mut lines = vec![format!(
                "Blender object {} ({}) in {file_name}, scene {scene_name}.",
                object.name, kind
            )];
            if !object.collections.is_empty() {
                lines.push(format!("Collections: {}.", object.collections.join(", ")));
            }
            if !object.materials.is_empty() {
                lines.push(format!("Materials: {}.", object.materials.join(", ")));
            }
            if !object.modifiers.is_empty() {
                lines.push(format!("Modifiers: {}.", object.modifiers.join(", ")));
            }
            if let Some(parent) = &object.parent {
                lines.push(format!("Parent object: {parent}."));
            }
            if let Some(location) = &object.location {
                lines.push(format!("Location: {}.", format_vec(location)));
            }
            if let Some(dimensions) = &object.dimensions {
                lines.push(format!("Dimensions: {}.", format_vec(dimensions)));
            }
            let mut links: Vec<(&str, String)> = object
                .materials
                .iter()
                .map(|name| ("material", name.clone()))
                .collect();
            links.extend(
                object
                    .collections
                    .iter()
                    .map(|name| ("collection", name.clone())),
            );
            if let Some(parent) = &object.parent {
                links.push(("object", parent.clone()));
            }
            blocks.push((
                "object",
                object.name.clone(),
                lines.join("\n"),
                object.collections.first().cloned(),
                links,
            ));
        }

        for material in &dump.materials {
            let mut lines = vec![format!(
                "Blender material {} in {file_name}, scene {scene_name}.",
                material.name
            )];
            if let Some(summary) = &material.summary {
                lines.push(summary.clone());
            }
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
                parts.push(if use_nodes {
                    "node-based".to_string()
                } else {
                    "no nodes".to_string()
                });
            }
            if !parts.is_empty() {
                lines.push(format!("Properties: {}.", parts.join(", ")));
            }
            let users: Vec<&str> = dump
                .objects
                .iter()
                .filter(|object| object.materials.iter().any(|name| name == &material.name))
                .map(|object| object.name.as_str())
                .collect();
            if !users.is_empty() {
                lines.push(format!("Used by: {}.", users.join(", ")));
            }
            blocks.push((
                "material",
                material.name.clone(),
                lines.join("\n"),
                None,
                Vec::new(),
            ));
        }

        for collection in &dump.collections {
            let mut lines = vec![format!(
                "Blender collection {} in {file_name}, scene {scene_name}.",
                collection.name
            )];
            if let Some(parent) = &collection.parent {
                lines.push(format!("Parent collection: {parent}."));
            }
            if !collection.objects.is_empty() {
                lines.push(format!("Objects: {}.", collection.objects.join(", ")));
            }
            let links = collection
                .parent
                .as_ref()
                .map(|parent| vec![("collection", parent.clone())])
                .unwrap_or_default();
            blocks.push((
                "collection",
                collection.name.clone(),
                lines.join("\n"),
                Some(collection.name.clone()),
                links,
            ));
        }

        for group in &dump.node_groups {
            let kind = group.group_type.as_deref().unwrap_or("node").to_lowercase();
            let content = format!(
                "Blender node group {} ({}) in {file_name}, scene {scene_name}.",
                group.name, kind
            );
            blocks.push(("node_group", group.name.clone(), content, None, Vec::new()));
        }

        for (kind, name, content, collection, link_targets) in blocks {
            let page = SourcePage {
                path: file.path.display().to_string(),
                rel_path: doc_id(&blend_rel, kind, &name),
                concept: concept_key(&blend_rel, kind, &name),
                raw_concept: name.clone(),
                content: format!("# {name}\n\n{content}"),
                links: link_targets
                    .iter()
                    .map(|(target_kind, target_name)| {
                        concept_key(&blend_rel, target_kind, target_name)
                    })
                    .collect::<HashSet<_>>(),
                headings: vec![name.clone()],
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
            record.metadata.insert("type".to_string(), kind.to_string());
            record
                .metadata
                .insert("blend_file".to_string(), blend_rel.clone());
            if let Some(collection) = collection {
                record.metadata.insert("collection".to_string(), collection);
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
}
