use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::sqlite::Row;

pub const FORMAT: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    pub format: u32,
    pub created_at: String,
    pub source_home: String,
    pub user_version: i64,
    pub root_session_id: String,
    pub sessions: Vec<String>,
    pub workspaces: Vec<String>,
    #[serde(default)]
    pub row_counts: BTreeMap<String, usize>,
    #[serde(default)]
    pub file_count: usize,
    #[serde(default)]
    pub titles: BTreeMap<String, Option<String>>,
    /// Transform rule sets applied after backup, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transforms: Vec<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An unpacked archive directory: `manifest.json`, `db/<table>.json`, `files/...`.
#[derive(Debug, Clone)]
pub struct Archive {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub tables: BTreeMap<String, Vec<Row>>,
}

impl Archive {
    pub fn load(path: &Path) -> Result<Self> {
        if path.is_file() {
            bail!(
                "{} is a file; autorepo app archives are directories. If this is a zip from the Python prototype, extract it first (Expand-Archive {} <dir>)",
                path.display(),
                path.display()
            );
        }
        let manifest_path = path.join("manifest.json");
        if !manifest_path.is_file() {
            return Err(crate::error::AppError::precondition(
                crate::error::codes::NOT_FOUND,
                format!(
                    "{} is not an autorepo app snapshot (no manifest.json)",
                    path.display()
                ),
            )
            .into());
        }
        let text = fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read {}", manifest_path.display()))?;
        let manifest: Manifest = serde_json::from_str(&text)
            .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
        if manifest.format != FORMAT {
            bail!(
                "unsupported archive format {} (expected {FORMAT})",
                manifest.format
            );
        }
        let mut tables = BTreeMap::new();
        let db_dir = path.join("db");
        if db_dir.is_dir() {
            for entry in fs::read_dir(&db_dir)? {
                let entry = entry?;
                let file = entry.path();
                if file.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let Some(table) = file.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                let rows: Vec<Row> = serde_json::from_str(&fs::read_to_string(&file)?)
                    .with_context(|| format!("failed to parse {}", file.display()))?;
                tables.insert(table.to_owned(), rows);
            }
        }
        Ok(Self {
            dir: path.to_path_buf(),
            manifest,
            tables,
        })
    }

    pub fn files_dir(&self) -> PathBuf {
        self.dir.join("files")
    }

    /// Home-relative file paths (forward slashes), sorted.
    pub fn file_paths(&self) -> Result<Vec<String>> {
        let root = self.files_dir();
        let mut out = Vec::new();
        if root.is_dir() {
            walk_files(&root, &mut |file| {
                let relative = file.strip_prefix(&root)?;
                out.push(
                    relative
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/"),
                );
                Ok(())
            })?;
        }
        out.sort();
        Ok(out)
    }

    pub fn file_path(&self, relative: &str) -> PathBuf {
        join_relative(&self.files_dir(), relative)
    }

    pub fn rows(&self, table: &str) -> &[Row] {
        self.tables.get(table).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn refresh_counts(&mut self) -> Result<()> {
        self.tables.retain(|_, rows| !rows.is_empty());
        self.manifest.row_counts = self
            .tables
            .iter()
            .map(|(table, rows)| (table.clone(), rows.len()))
            .collect();
        self.manifest.file_count = self.file_paths()?.len();
        Ok(())
    }

    /// Write `manifest.json` and `db/*.json`, replacing any stale table files.
    pub fn save(&mut self) -> Result<()> {
        self.refresh_counts()?;
        let db_dir = self.dir.join("db");
        if db_dir.is_dir() {
            fs::remove_dir_all(&db_dir)?;
        }
        fs::create_dir_all(&db_dir)?;
        for (table, rows) in &self.tables {
            fs::write(
                db_dir.join(format!("{table}.json")),
                serde_json::to_vec(rows)?,
            )?;
        }
        fs::write(
            self.dir.join("manifest.json"),
            serde_json::to_vec_pretty(&self.manifest)?,
        )?;
        Ok(())
    }
}

/// Files whose content is rewritten as UTF-8 text (ids, paths, transforms).
pub fn is_text_path(relative: &str) -> bool {
    let name = relative.rsplit(['/', '\\']).next().unwrap_or(relative);
    match name.rsplit_once('.') {
        None => true,
        Some(("", _)) => true,
        Some((_, ext)) => matches!(
            ext.to_ascii_lowercase().as_str(),
            "jsonl" | "json" | "yaml" | "yml" | "md" | "txt" | "csv" | "html"
        ),
    }
}

pub fn join_relative(root: &Path, relative: &str) -> PathBuf {
    relative
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

pub fn walk_files(dir: &Path, visit: &mut dyn FnMut(&Path) -> Result<()>) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("failed to read {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk_files(&path, visit)?;
        } else if kind.is_file() {
            visit(&path)?;
        }
    }
    Ok(())
}

/// Fail unless `out` is missing or an empty directory, then create it.
pub fn prepare_out_dir(out: &Path) -> Result<()> {
    if out.is_file() {
        bail!("{} already exists as a file", out.display());
    }
    if out.is_dir() && fs::read_dir(out)?.next().is_some() {
        bail!(
            "{} already exists and is not empty; choose a new --out",
            out.display()
        );
    }
    fs::create_dir_all(out)?;
    Ok(())
}

pub fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    walk_files(from, &mut |file| {
        let dest = to.join(file.strip_prefix(from)?);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(file, &dest).with_context(|| format!("failed to copy {}", file.display()))?;
        Ok(())
    })
}
