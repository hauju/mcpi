//! Folder import follows the dashboard: each SKILL.md owns the files beneath
//! its directory, up to the next nested SKILL.md.
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const MAX_MARKDOWN: usize = 128 * 1024;
const MAX_PACKAGE: usize = 2 * 1024 * 1024;
const MAX_REFERENCES: usize = 20;

type Files = BTreeMap<String, String>;

#[derive(Default)]
struct Folder {
    root: PathBuf,
    paths: Vec<PathBuf>,
    errors: Vec<String>,
}

// Read a directory before descending so ownership doesn't depend on whether
// the filesystem returns SKILL.md before or after its siblings.
fn discover(
    dir: &Path,
    folders: &mut Vec<Folder>,
    parent: Option<usize>,
    single: bool,
    errors: &mut Vec<String>,
) {
    let mut entries = Vec::new();
    let mut read_errors = Vec::new();
    match fs::read_dir(dir) {
        Ok(children) => {
            for entry in children {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        read_errors.push(format!("could not scan {}: {err}", dir.display()));
                        continue;
                    }
                };
                let name = entry.file_name();
                if name.as_encoded_bytes().starts_with(b".")
                    || name == "node_modules"
                    || name == "target"
                {
                    continue;
                }
                match entry.file_type() {
                    Ok(ty) => entries.push((ty, entry.path())),
                    Err(err) => read_errors.push(format!("{}: {err}", entry.path().display())),
                }
            }
        }
        Err(err) => read_errors.push(format!("could not scan {}: {err}", dir.display())),
    }

    let owner = if entries
        .iter()
        .any(|(ty, path)| ty.is_file() && path.ends_with("SKILL.md"))
    {
        if single && parent.is_some() {
            return;
        }
        folders.push(Folder {
            root: dir.into(),
            ..Default::default()
        });
        Some(folders.len() - 1)
    } else {
        parent
    };
    if let Some(i) = owner {
        folders[i].errors.append(&mut read_errors);
    } else {
        errors.append(&mut read_errors);
    }
    for (ty, path) in entries {
        if ty.is_dir() {
            discover(&path, folders, owner, single, errors);
        } else if ty.is_file()
            && let Some(i) = owner
        {
            folders[i].paths.push(path);
        }
    }
}

fn scan(path: &Path) -> Result<(Vec<Folder>, Vec<String>), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let single = meta.is_file() && path.ends_with("SKILL.md");
    let root = if single {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    } else if meta.is_dir() {
        path
    } else {
        return Err(format!(
            "expected a directory or SKILL.md: {}",
            path.display()
        ));
    };
    let mut folders = Vec::new();
    let mut errors = Vec::new();
    discover(root, &mut folders, None, single, &mut errors);
    folders.sort_by(|a, b| {
        a.root
            .file_name()
            .cmp(&b.root.file_name())
            .then(a.root.cmp(&b.root))
    });
    if folders.is_empty() && errors.is_empty() {
        return Err(format!("no SKILL.md found in {}", root.display()));
    }
    Ok((folders, errors))
}

fn valid_reference(path: &str) -> bool {
    path.starts_with("references/")
        && path.len() <= 200
        && path.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
        && [".md", ".json", ".txt"]
            .iter()
            .any(|ext| path.ends_with(ext))
}

fn package(mut folder: Folder, mut warn: impl FnMut(String)) -> Result<Files, String> {
    if !folder.errors.is_empty() {
        return Err(folder.errors.join("\n"));
    }
    folder.paths.sort();
    let mut files = Files::new();
    let mut total = 0;
    let mut refs = 0;
    for path in folder.paths {
        let rel = path
            .strip_prefix(&folder.root)
            .expect("discovered under root");
        let rel = rel
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let main = rel == "SKILL.md";
        if !main && !valid_reference(&rel) {
            warn(format!(
                "skipping {} (unsupported reference path)",
                path.display()
            ));
            continue;
        }
        let limit = if main { MAX_MARKDOWN } else { MAX_PACKAGE };
        let mut bytes = Vec::new();
        fs::File::open(&path)
            .and_then(|f| f.take(limit as u64 + 1).read_to_end(&mut bytes))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let oversized = bytes.len() > limit;
        let binary = bytes.contains(&0)
            || std::str::from_utf8(&bytes).is_err_and(|e| !oversized || e.error_len().is_some());
        if binary {
            let message = format!("{} contains binary or non-UTF-8 content", path.display());
            if main {
                return Err(message);
            }
            warn(format!("skipping {message}"));
            continue;
        }
        if main && oversized {
            return Err("SKILL.md exceeds 128 KiB".into());
        }
        total += bytes.len();
        if total > MAX_PACKAGE {
            return Err("package exceeds 2 MiB".into());
        }
        if !main {
            refs += 1;
            if refs > MAX_REFERENCES {
                return Err("package exceeds 20 references".into());
            }
        }
        let text = String::from_utf8(bytes).expect("validated UTF-8 within size limit");
        if main {
            let normalized = text.replace("\r\n", "\n");
            let (_, body) = normalized
                .strip_prefix("---\n")
                .and_then(|s| s.split_once("\n---\n"))
                .ok_or("start SKILL.md with YAML frontmatter")?;
            if body.trim().is_empty() {
                return Err("SKILL.md requires nonempty instructions".into());
            }
        }
        files.insert(rel, text);
    }
    Ok(files)
}

#[derive(Deserialize)]
struct Published {
    name: String,
    version: i32,
    created: bool,
    assigned: bool,
}

#[derive(Serialize)]
struct PublishRequest<'a> {
    files: &'a Files,
    assign: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_proposals: Option<bool>,
}

async fn publish(
    client: &reqwest::Client,
    url: &str,
    key: &str,
    request: PublishRequest<'_>,
) -> Result<Published, String> {
    let res = client
        .post(url)
        .bearer_auth(key)
        .json(&request)
        .send()
        .await
        .map_err(|e| format!("could not reach {url}: {e}"))?;
    let status = res.status();
    if !status.is_success() {
        let body = res
            .text()
            .await
            .map_err(|e| format!("HTTP {status}: {e}"))?;
        let json = serde_json::from_str::<serde_json::Value>(&body).ok();
        let message = json
            .as_ref()
            .and_then(|v| v["error"].as_str())
            .unwrap_or(body.trim());
        return Err(format!("HTTP {status}: {message}"));
    }
    res.json()
        .await
        .map_err(|e| format!("unexpected response from {url}: {e}"))
}

pub(super) async fn push(
    path: &Path,
    site: &str,
    key: Option<&str>,
    assign: bool,
    allow_proposals: Option<bool>,
    dry_run: bool,
) -> Result<(), String> {
    let (folders, errors) = scan(path)?;
    let mut failures = errors.len();
    for error in errors {
        eprintln!("error: {error}");
    }
    let client = reqwest::Client::new();
    let url = format!("{}/api/gateway/skills/publish", site.trim_end_matches('/'));
    for folder in folders {
        let root = folder.root.clone();
        let result = async {
            let files = package(folder, |msg| eprintln!("warning: {msg}"))?;
            if dry_run {
                let size: usize = files.values().map(String::len).sum();
                println!(
                    "dry-run: {} ({} files, {size} bytes)",
                    root.display(),
                    files.len()
                );
            } else {
                let request = PublishRequest {
                    files: &files,
                    assign,
                    allow_proposals,
                };
                let result = publish(&client, &url, key.ok_or("missing API key")?, request).await?;
                let action = if result.created {
                    "published"
                } else {
                    "unchanged"
                };
                let pin = if result.assigned {
                    "pinned"
                } else {
                    "library only"
                };
                println!("{action}: {} v{} ({pin})", result.name, result.version);
            }
            Ok::<_, String>(())
        }
        .await;
        if let Err(e) = result {
            failures += 1;
            eprintln!("error: {}: {e}", root.display());
        }
    }
    if failures > 0 {
        return Err(format!("{failures} skill scan or publish failure(s)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
