//! Embedded coaching skills and their native MCP resource binding (ADR-0015).

use std::sync::OnceLock;

use rmcp::ErrorData;
use rmcp::model::{
    CacheScope, GetSkillResult, ListSkillsResult, PaginatedRequestParams, ReadResourceResult,
    Resource, ResourceContents, Skill, SkillFrontmatter, SkillResource, SkillResources,
};

use crate::{PUBLIC_DISCOVERY_TTL_MS, validate_single_page_request};

struct Bundle {
    name: &'static str,
    files: &'static [(&'static str, &'static str)],
}

// Only these files enter the binary. Never resolve a client URI against the filesystem.
macro_rules! bundle {
    ($name:literal, [$($path:literal),+]) => {
        Bundle {
            name: $name,
            files: &[$(($path, include_str!(concat!("../skills/", $name, "/", $path)))),+],
        }
    };
}

const BUNDLES: &[Bundle] = &[
    bundle!(
        "intervals-analyze-training",
        ["SKILL.md", "references/session.md", "references/period.md"]
    ),
    bundle!(
        "intervals-assess-recovery",
        ["SKILL.md", "references/recovery.md"]
    ),
    bundle!(
        "intervals-compare-periods",
        ["SKILL.md", "references/comparison.md"]
    ),
    bundle!("intervals-analyze-race", ["SKILL.md", "references/race.md"]),
    bundle!(
        "intervals-track-progress",
        ["SKILL.md", "references/progress.md"]
    ),
    bundle!(
        "intervals-plan-training",
        ["SKILL.md", "references/planning.md"]
    ),
    bundle!(
        "intervals-modify-training",
        ["SKILL.md", "references/calendar.md"]
    ),
    bundle!(
        "intervals-annotate-activity",
        ["SKILL.md", "references/lactate.md"]
    ),
    bundle!(
        "intervals-manage-profile",
        ["SKILL.md", "references/thresholds.md"]
    ),
    bundle!("intervals-manage-gear", ["SKILL.md", "references/gear.md"]),
    bundle!("intervals-raw-data", ["SKILL.md", "references/query.md"]),
];

struct File {
    uri: String,
    text: &'static str,
}

struct Catalog {
    skills: Vec<Skill>,
    files: Vec<File>,
}

impl Catalog {
    fn build() -> Result<Self, String> {
        let mut catalog = Self {
            skills: Vec::new(),
            files: Vec::new(),
        };
        for bundle in BUNDLES {
            let uri = format!("skill://{}/SKILL.md", bundle.name);
            let entrypoint = bundle
                .files
                .iter()
                .find(|(path, _)| *path == "SKILL.md")
                .ok_or_else(|| format!("Missing entrypoint: {}", bundle.name))?
                .1;
            // JSON flow mappings are valid YAML and preserve all authored fields.
            let frontmatter = entrypoint
                .strip_prefix("---\n")
                .and_then(|text| text.split_once("\n---\n"))
                .ok_or_else(|| format!("Missing frontmatter: {}", bundle.name))?
                .0;
            let frontmatter: SkillFrontmatter = serde_json::from_str(frontmatter)
                .map_err(|error| format!("Invalid frontmatter for {}: {error}", bundle.name))?;
            let mut manifest = Vec::new();
            for (path, text) in bundle.files {
                let file_uri = format!("skill://{}/{path}", bundle.name);
                manifest.push(SkillResource::from_bytes(&file_uri, text.as_bytes()));
                catalog.files.push(File {
                    uri: file_uri,
                    text,
                });
            }
            catalog.skills.push(Skill::new(
                uri,
                frontmatter,
                SkillResources::Files(manifest),
            ));
        }
        rmcp::model::validate_skills(&catalog.skills).map_err(|error| error.to_string())?;
        Ok(catalog)
    }
}

fn catalog() -> Result<&'static Catalog, ErrorData> {
    static CATALOG: OnceLock<Result<Catalog, String>> = OnceLock::new();
    CATALOG
        .get_or_init(Catalog::build)
        .as_ref()
        .map_err(|error| {
            ErrorData::internal_error(format!("Embedded skill catalog: {error}"), None)
        })
}

pub(crate) fn list(request: Option<PaginatedRequestParams>) -> Result<ListSkillsResult, ErrorData> {
    validate_single_page_request(request)?;
    Ok(ListSkillsResult::with_all_items(catalog()?.skills.clone())
        .with_cache_scope(CacheScope::Public)
        .with_ttl_ms(PUBLIC_DISCOVERY_TTL_MS))
}

pub(crate) fn get(uri: &str) -> Result<GetSkillResult, ErrorData> {
    let skill = catalog()?
        .skills
        .iter()
        .find(|skill| skill.uri == uri)
        .ok_or_else(|| ErrorData::invalid_params("Unknown skill URI", None))?;
    Ok(GetSkillResult::new(skill.clone())
        .with_cache_scope(CacheScope::Public)
        .with_ttl_ms(PUBLIC_DISCOVERY_TTL_MS))
}

pub(crate) fn resources() -> Result<Vec<Resource>, ErrorData> {
    Ok(catalog()?
        .skills
        .iter()
        .map(|skill| {
            Resource::new(&skill.uri, &skill.frontmatter.name)
                .with_description(&skill.frontmatter.description)
                .with_mime_type("text/markdown")
        })
        .collect())
}

pub(crate) fn read(uri: &str) -> Result<ReadResourceResult, ErrorData> {
    let file = catalog()?
        .files
        .iter()
        .find(|file| file.uri == uri)
        .ok_or_else(|| ErrorData::resource_not_found("Unknown skill resource URI", None))?;
    Ok(ReadResourceResult::new(vec![
        ResourceContents::text(file.text, &file.uri).with_mime_type("text/markdown"),
    ])
    .with_cache_scope(CacheScope::Public)
    .with_ttl_ms(PUBLIC_DISCOVERY_TTL_MS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_include_every_packaged_file() {
        fn files_under(directory: &std::path::Path) -> Vec<std::path::PathBuf> {
            let mut files = Vec::new();
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    files.extend(files_under(&path));
                } else {
                    files.push(path);
                }
            }
            files
        }

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
        let mut packaged = files_under(&root);
        let mut embedded: Vec<_> = BUNDLES
            .iter()
            .flat_map(|bundle| {
                let root = &root;
                bundle
                    .files
                    .iter()
                    .map(move |(path, _)| root.join(bundle.name).join(path))
            })
            .collect();
        packaged.sort();
        embedded.sort();
        assert_eq!(packaged, embedded);
    }

    #[test]
    fn every_intent_has_a_skill_and_no_reference_is_missing() {
        let catalog = catalog().unwrap();
        let names: std::collections::HashSet<_> =
            catalog.skills.iter().map(|skill| skill.name()).collect();
        for intent in crate::all_intent_handlers() {
            let name = format!("intervals-{}", intent.name().replace('_', "-"));
            assert!(
                names.contains(name.as_str()),
                "Missing skill for {}",
                intent.name()
            );
        }
        for file in &catalog.files {
            // All authored links are relative Markdown links. Resolve them on this server.
            let parent = file.uri.rsplit_once('/').unwrap().0;
            for tail in file.text.split("](").skip(1) {
                let path = tail.split(')').next().unwrap();
                let target = format!("{parent}/{path}");
                assert!(
                    catalog.files.iter().any(|file| file.uri == target),
                    "Unserved reference: {target}"
                );
            }
        }
    }

    #[test]
    fn skill_manifest_detects_content_changes() {
        let catalog = catalog().unwrap();
        let SkillResources::Files(files) = &catalog.skills[0].resources else {
            panic!("static manifest")
        };
        let file = catalog
            .files
            .iter()
            .find(|file| file.uri == files[0].uri)
            .unwrap();
        files[0].verify(file.text.as_bytes()).unwrap();
        let mut changed = file.text.as_bytes().to_vec();
        changed[0] ^= 1;
        assert!(files[0].verify(&changed).is_err());
        changed.push(b' ');
        assert!(files[0].verify(&changed).is_err());
    }
}
