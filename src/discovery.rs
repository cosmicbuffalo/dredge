use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use serde_json::Value;

use crate::model::{Provider, TranscriptFile};
use crate::normalize::normalize_path;
use crate::paths::AppPaths;

pub fn discover(paths: &AppPaths) -> Result<Vec<TranscriptFile>> {
    let mut files = Vec::new();
    discover_claude(&paths.claude_root, &mut files);
    discover_codex(&paths.codex_root, &mut files);
    discover_cortex(&paths.cortex_root, &mut files);
    discover_pi(&paths.pi_root, &mut files);
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

fn discover_claude(root: &Path, files: &mut Vec<TranscriptFile>) {
    let projects = root.join("projects");
    for project in readable_dirs(&projects) {
        for path in readable_files(&project) {
            if path.extension().and_then(|part| part.to_str()) == Some("jsonl") {
                push_file(Provider::Claude, path, files);
            }
        }
    }
}

fn discover_codex(root: &Path, files: &mut Vec<TranscriptFile>) {
    let sessions = root.join("sessions");
    for year in readable_dirs(&sessions) {
        for month in readable_dirs(&year) {
            for day in readable_dirs(&month) {
                for path in readable_files(&day) {
                    let name = path
                        .file_name()
                        .and_then(|part| part.to_str())
                        .unwrap_or("");
                    if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                        push_file(Provider::Codex, path, files);
                    }
                }
            }
        }
    }
}

/// Cortex Code writes each conversation to `conversations/<id>.history.jsonl`,
/// with its title and working directory in the `<id>.json` sidecar beside it.
fn discover_cortex(root: &Path, files: &mut Vec<TranscriptFile>) {
    for path in readable_files(&root.join("conversations")) {
        let name = path
            .file_name()
            .and_then(|part| part.to_str())
            .unwrap_or("");
        let Some(id) = name.strip_suffix(".history.jsonl") else {
            continue;
        };
        let sidecar = path.with_file_name(format!("{id}.json"));
        push_file(Provider::Cortex, path, files);
        // The title arrives in the sidecar after the first exchange without
        // touching the transcript, so its mtime counts too: a retitled
        // conversation is reindexed like one with new messages.
        if let (Some(file), Some(sidecar_mtime)) = (files.last_mut(), mtime_ns(&sidecar)) {
            file.mtime_ns = file.mtime_ns.max(sidecar_mtime);
        }
    }
}

/// Pi groups sessions by working directory (`--<path>--/<ts>_<id>.jsonl`); an
/// overridden session directory may also hold them directly.
fn discover_pi(root: &Path, files: &mut Vec<TranscriptFile>) {
    let jsonl = |path: &PathBuf| path.extension().and_then(|part| part.to_str()) == Some("jsonl");
    for path in readable_files(root).into_iter().filter(jsonl) {
        push_file(Provider::Pi, path, files);
    }
    for dir in readable_dirs(root) {
        for path in readable_files(&dir).into_iter().filter(jsonl) {
            push_file(Provider::Pi, path, files);
        }
    }
}

fn mtime_ns(path: &Path) -> Option<u128> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_nanos())
}

fn readable_dirs(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(|kind| kind.is_dir())
                .map(|_| entry.path())
        })
        .collect()
}

fn readable_files(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(|kind| kind.is_file())
                .map(|_| entry.path())
        })
        .collect()
}

fn push_file(provider: Provider, path: PathBuf, files: &mut Vec<TranscriptFile>) {
    let Ok(metadata) = fs::metadata(&path) else {
        return;
    };
    let mtime_ns = mtime_ns(&path).unwrap_or(0);
    files.push(TranscriptFile {
        provider,
        path: normalize_path(&path),
        size: metadata.len(),
        mtime_ns,
    });
}

pub fn codex_thread_names(root: &Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Ok(contents) = fs::read_to_string(root.join("session_index.jsonl")) else {
        return names;
    };
    for line in contents.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let id = string_at(&value, &["id"])
            .or_else(|| string_at(&value, &["session_id"]))
            .or_else(|| string_at(&value, &["thread_id"]));
        let title = string_at(&value, &["thread_name"])
            .or_else(|| string_at(&value, &["name"]))
            .map(crate::normalize::bounded_display_text);
        if let (Some(id), Some(title)) = (id, title)
            && !title.is_empty()
        {
            names.insert(id.to_owned(), title);
        }
    }
    names
}

fn string_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter()
        .try_fold(value, |current, key| current.get(key))?
        .as_str()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn discovery_excludes_nested_claude_agents_and_wrong_codex_layouts() {
        let temp = tempdir().unwrap();
        let claude = temp.path().join("claude");
        let codex = temp.path().join("codex");
        fs::create_dir_all(claude.join("projects/p/agents")).unwrap();
        fs::write(claude.join("projects/p/session.jsonl"), "").unwrap();
        fs::write(claude.join("projects/p/agents/sub.jsonl"), "").unwrap();
        fs::create_dir_all(codex.join("sessions/2026/01/02")).unwrap();
        fs::write(codex.join("sessions/2026/01/02/rollout-a.jsonl"), "").unwrap();
        fs::write(codex.join("sessions/2026/01/02/other.jsonl"), "").unwrap();
        let paths = AppPaths {
            claude_root: claude,
            codex_root: codex,
            cortex_root: temp.path().join("cortex"),
            pi_root: temp.path().join("pi"),
            data_root: temp.path().join("data"),
        };
        let found = discover(&paths).unwrap();
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn finds_pi_sessions_grouped_by_directory_or_flat() {
        let temp = tempdir().unwrap();
        let pi = temp.path().join("pi");
        fs::create_dir_all(pi.join("--work-app--")).unwrap();
        fs::write(pi.join("--work-app--/2026-12-09T18-00-00-000Z_a.jsonl"), "").unwrap();
        fs::write(pi.join("--work-app--/notes.txt"), "").unwrap();
        fs::write(pi.join("2026-12-09T18-00-00-000Z_b.jsonl"), "").unwrap();
        let paths = AppPaths {
            claude_root: temp.path().join("claude"),
            codex_root: temp.path().join("codex"),
            cortex_root: temp.path().join("cortex"),
            pi_root: pi,
            data_root: temp.path().join("data"),
        };
        let found = discover(&paths).unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|file| file.provider == Provider::Pi));
    }

    // The sidecar's mtime counts, so a title that arrives after the last
    // message still reindexes the conversation.
    #[test]
    fn finds_cortex_conversations_and_counts_the_sidecar_mtime() {
        let temp = tempdir().unwrap();
        let conversations = temp.path().join("cortex/conversations");
        fs::create_dir_all(&conversations).unwrap();
        let transcript = conversations.join("abc.history.jsonl");
        let sidecar = conversations.join("abc.json");
        fs::write(&transcript, "{}\n").unwrap();
        fs::write(&sidecar, "{}").unwrap();
        fs::write(conversations.join("notes.jsonl"), "").unwrap();
        let old = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let new = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        fs::File::options()
            .write(true)
            .open(&transcript)
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&sidecar)
            .unwrap()
            .set_modified(new)
            .unwrap();
        let paths = AppPaths {
            claude_root: temp.path().join("claude"),
            codex_root: temp.path().join("codex"),
            cortex_root: temp.path().join("cortex"),
            pi_root: temp.path().join("pi"),
            data_root: temp.path().join("data"),
        };
        let found = discover(&paths).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].provider, Provider::Cortex);
        assert_eq!(found[0].mtime_ns, 1_800_000_000 * 1_000_000_000);
    }
}
