use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::model::{Provider, Session, TranscriptFile};
use crate::normalize::{
    bounded_display_text, clean_text, normalize_path, parse_timestamp, terminal_safe,
};

const MAX_CONVERSATION_BYTES: usize = 16 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

pub fn parse(
    file: &TranscriptFile,
    codex_titles: &HashMap<String, String>,
) -> Result<Option<Session>> {
    match file.provider {
        Provider::Claude => parse_claude(file),
        Provider::Codex => parse_codex(file, codex_titles),
        Provider::Cortex => parse_cortex(file),
        Provider::Pi => parse_pi(file),
    }
}

#[derive(Default)]
struct Accumulator {
    first_prompt: Option<String>,
    conversation: String,
    started_at: Option<i64>,
    updated_at: Option<i64>,
    cwd: Option<String>,
    git_branch: Option<String>,
}

impl Accumulator {
    fn add_message(&mut self, role: &str, text: String) {
        if text.is_empty() || self.conversation.len() >= MAX_CONVERSATION_BYTES {
            return;
        }
        if role == "user" && self.first_prompt.is_none() {
            self.first_prompt = Some(bounded_display_text(&text));
        }
        let remaining = MAX_CONVERSATION_BYTES.saturating_sub(self.conversation.len());
        if !self.conversation.is_empty() && remaining > 0 {
            self.conversation.push('\n');
        }
        let remaining = MAX_CONVERSATION_BYTES.saturating_sub(self.conversation.len());
        let end = text
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|index| *index <= remaining)
            .last()
            .unwrap_or(0);
        if text.len() <= remaining {
            self.conversation.push_str(&text);
        } else {
            self.conversation.push_str(&text[..end]);
        }
    }

    fn observe_timestamp(&mut self, timestamp: Option<i64>) {
        if let Some(timestamp) = timestamp {
            self.started_at = Some(self.started_at.map_or(timestamp, |old| old.min(timestamp)));
            self.updated_at = Some(self.updated_at.map_or(timestamp, |old| old.max(timestamp)));
        }
    }
}

fn parse_claude(file: &TranscriptFile) -> Result<Option<Session>> {
    let mut accumulator = Accumulator::default();
    let mut custom_title = None;
    let mut ai_title = None;
    let mut legacy_title = None;
    let mut excluded = false;
    for_each_json_line(file, |value| {
        let record_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        if value.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || value.get("agentId").is_some()
            || is_noninteractive_source(&value)
        {
            excluded = true;
        }
        if let Some(cwd) = text_value(&value, &["cwd"]) {
            accumulator.cwd = Some(cwd.to_owned());
        }
        if let Some(branch) = text_value(&value, &["gitBranch"]) {
            accumulator.git_branch = Some(branch.to_owned());
        }
        accumulator.observe_timestamp(
            value
                .get("timestamp")
                .and_then(parse_timestamp)
                .or_else(|| value.get("created_at").and_then(parse_timestamp)),
        );
        match record_type {
            "custom-title" | "custom_title" => {
                custom_title = first_text(&value, &["customTitle", "title", "name"])
            }
            "ai-title" | "ai_title" => ai_title = first_text(&value, &["aiTitle", "title", "name"]),
            "summary" | "title" => legacy_title = first_text(&value, &["summary", "title"]),
            "user" | "assistant" => {
                let role = value
                    .pointer("/message/role")
                    .and_then(Value::as_str)
                    .unwrap_or(record_type);
                if matches!(role, "user" | "assistant") {
                    let content = value.pointer("/message/content");
                    let text = extract_content(content, role == "user");
                    if !text.is_empty() {
                        accumulator.add_message(role, text);
                    }
                }
            }
            _ => {}
        }
    })?;
    if excluded || accumulator.first_prompt.is_none() {
        return Ok(None);
    }
    let session_id = file
        .path
        .file_stem()
        .and_then(|part| part.to_str())
        .unwrap_or_default()
        .to_owned();
    let (title, title_source) = choose_title(
        custom_title.map(|title| (title, "custom")),
        ai_title.map(|title| (title, "ai")),
        legacy_title.map(|title| (title, "ai")),
        accumulator.first_prompt.clone(),
    );
    Ok(Some(finish_session(
        Provider::Claude,
        session_id,
        title,
        title_source,
        accumulator,
        file,
    )))
}

fn parse_codex(
    file: &TranscriptFile,
    thread_names: &HashMap<String, String>,
) -> Result<Option<Session>> {
    let mut accumulator = Accumulator::default();
    let mut session_id = None;
    let mut excluded = false;
    for_each_json_line(file, |value| {
        let record_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = value.get("payload").unwrap_or(&value);
        accumulator.observe_timestamp(
            value
                .get("timestamp")
                .and_then(parse_timestamp)
                .or_else(|| payload.get("timestamp").and_then(parse_timestamp)),
        );
        if record_type == "session_meta" {
            if let Some(id) =
                text_value(payload, &["id"]).or_else(|| text_value(payload, &["session_id"]))
            {
                session_id = Some(id.to_owned());
            }
            if let Some(cwd) = text_value(payload, &["cwd"]) {
                accumulator.cwd = Some(cwd.to_owned());
            }
            if let Some(branch) = text_value(payload, &["git", "branch"])
                .or_else(|| text_value(payload, &["git_branch"]))
            {
                accumulator.git_branch = Some(branch.to_owned());
            }
            excluded |= codex_source_excluded(payload.get("source"));
            excluded |= payload
                .get("thread_source")
                .and_then(Value::as_str)
                .is_some_and(|source| source != "user");
        } else if record_type == "response_item"
            && payload.get("type").and_then(Value::as_str) == Some("message")
        {
            let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
            if matches!(role, "user" | "assistant") {
                let text = extract_content(payload.get("content"), role == "user");
                if !text.is_empty() {
                    accumulator.add_message(role, text);
                }
            }
        }
    })?;
    if excluded || accumulator.first_prompt.is_none() {
        return Ok(None);
    }
    let session_id = session_id.unwrap_or_else(|| {
        let stem = file
            .path
            .file_stem()
            .and_then(|part| part.to_str())
            .unwrap_or_default();
        stem.char_indices()
            .rev()
            .nth(35)
            .map(|(start, _)| stem[start..].to_owned())
            .unwrap_or_else(|| stem.trim_start_matches("rollout-").to_owned())
    });
    let index_title = thread_names.get(&session_id).cloned();
    let (title, title_source) = choose_title(
        None,
        index_title.map(|title| (title, "index")),
        None,
        accumulator.first_prompt.clone(),
    );
    Ok(Some(finish_session(
        Provider::Codex,
        session_id,
        title,
        title_source,
        accumulator,
        file,
    )))
}

fn parse_cortex(file: &TranscriptFile) -> Result<Option<Session>> {
    let Some(session_id) = file
        .path
        .file_name()
        .and_then(|part| part.to_str())
        .and_then(|name| name.strip_suffix(".history.jsonl"))
        .map(str::to_owned)
    else {
        return Ok(None);
    };
    let metadata = cortex_metadata(file, &session_id);
    // A subagent's conversation is driven by its parent, not the user, and
    // cannot be resumed on its own, like Claude's sidechains.
    if text_value(&metadata, &["session_type"]) == Some("subagent") {
        return Ok(None);
    }
    let mut accumulator = Accumulator {
        cwd: text_value(&metadata, &["working_directory"]).map(str::to_owned),
        git_branch: text_value(&metadata, &["git_branch"]).map(str::to_owned),
        ..Accumulator::default()
    };
    for_each_json_line(file, |value| {
        accumulator.observe_timestamp(
            value
                .get("created_on")
                .and_then(parse_timestamp)
                .or_else(|| value.get("user_sent_time").and_then(parse_timestamp))
                .or_else(|| value.get("assistant_sent_time").and_then(parse_timestamp)),
        );
        let role = value.get("role").and_then(Value::as_str).unwrap_or("");
        if matches!(role, "user" | "assistant") {
            let text = cortex_content(value.get("content"), role == "user");
            if !text.is_empty() {
                accumulator.add_message(role, text);
            }
        }
    })?;
    if accumulator.first_prompt.is_none() {
        return Ok(None);
    }
    // Cortex names a new conversation with this placeholder until its
    // generated title arrives; the prompt says more than the id.
    let placeholder = format!("Chat for session: {session_id}");
    let generated = first_text(&metadata, &["title"]).filter(|title| *title != placeholder);
    let (title, title_source) = choose_title(
        None,
        generated.map(|title| (title, "ai")),
        None,
        accumulator.first_prompt.clone(),
    );
    Ok(Some(finish_session(
        Provider::Cortex,
        session_id,
        title,
        title_source,
        accumulator,
        file,
    )))
}

/// Pi's session file opens with a `session` header (id, cwd), then one entry
/// per line. `message` entries hold the conversation; user and assistant text
/// is indexed, while system prompts, tool results, thinking and tool calls are
/// not. A `session_info` entry holds the name set with `/name`, which titles
/// the session as it does in Pi's own picker; the latest one wins.
fn parse_pi(file: &TranscriptFile) -> Result<Option<Session>> {
    let mut accumulator = Accumulator::default();
    let mut session_id = None;
    let mut name = None;
    for_each_json_line(file, |value| {
        accumulator.observe_timestamp(value.get("timestamp").and_then(parse_timestamp));
        match value.get("type").and_then(Value::as_str).unwrap_or("") {
            "session" => {
                if let Some(id) = text_value(&value, &["id"]) {
                    session_id = Some(id.to_owned());
                }
                if let Some(cwd) = text_value(&value, &["cwd"]) {
                    accumulator.cwd = Some(cwd.to_owned());
                }
            }
            "session_info" => name = first_text(&value, &["name"]),
            "message" => {
                let role = value
                    .pointer("/message/role")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if matches!(role, "user" | "assistant") {
                    let text = extract_content(value.pointer("/message/content"), role == "user");
                    if !text.is_empty() {
                        accumulator.add_message(role, text);
                    }
                }
            }
            _ => {}
        }
    })?;
    if accumulator.first_prompt.is_none() {
        return Ok(None);
    }
    // The header is the first line; the file name (`<timestamp>_<id>.jsonl`)
    // is the fallback for a file without one.
    let session_id = session_id.unwrap_or_else(|| {
        let stem = file
            .path
            .file_stem()
            .and_then(|part| part.to_str())
            .unwrap_or_default();
        stem.rsplit_once('_').map_or(stem, |(_, id)| id).to_owned()
    });
    let (title, title_source) = choose_title(
        name.map(|name| (name, "custom")),
        None,
        None,
        accumulator.first_prompt.clone(),
    );
    Ok(Some(finish_session(
        Provider::Pi,
        session_id,
        title,
        title_source,
        accumulator,
        file,
    )))
}

fn cortex_metadata(file: &TranscriptFile, session_id: &str) -> Value {
    std::fs::read(file.path.with_file_name(format!("{session_id}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null)
}

/// Cortex marks the text the user typed with `is_user_prompt`; the other
/// text blocks in a user message are context it injected (reminders, file
/// contents), which stay out of the index the way Claude's wrappers do.
/// Tool calls, tool results and thinking are skipped for every role.
fn cortex_content(content: Option<&Value>, user: bool) -> String {
    let Some(Value::Array(blocks)) = content else {
        return String::new();
    };
    let parts: Vec<&str> = blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter(|block| !user || block.get("is_user_prompt").and_then(Value::as_bool) == Some(true))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect();
    clean_text(&parts.join(" "))
}

fn for_each_json_line(file: &TranscriptFile, mut consume: impl FnMut(Value)) -> Result<()> {
    let input = File::open(&file.path)
        .with_context(|| format!("open transcript {}", file.path.display()))?;
    let mut reader = BufReader::new(input);
    let mut line = Vec::new();
    while let Some(within_limit) = read_bounded_line(&mut reader, &mut line)? {
        if within_limit && let Ok(value) = serde_json::from_slice(&line) {
            consume(value);
        }
    }
    Ok(())
}

fn read_bounded_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<Option<bool>> {
    line.clear();
    let mut within_limit = true;
    let mut saw_bytes = false;
    loop {
        let (consumed, ended) = {
            let available = reader.fill_buf().context("read transcript line")?;
            if available.is_empty() {
                return Ok(saw_bytes.then_some(within_limit));
            }
            saw_bytes = true;
            let consumed = available
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(available.len(), |position| position + 1);
            if within_limit {
                if line.len().saturating_add(consumed) <= MAX_LINE_BYTES {
                    line.extend_from_slice(&available[..consumed]);
                } else {
                    within_limit = false;
                    line.clear();
                }
            }
            (consumed, available.get(consumed - 1) == Some(&b'\n'))
        };
        reader.consume(consumed);
        if ended {
            return Ok(Some(within_limit));
        }
    }
}

fn finish_session(
    provider: Provider,
    session_id: String,
    title: Option<String>,
    title_source: Option<String>,
    accumulator: Accumulator,
    file: &TranscriptFile,
) -> Session {
    let fallback_time = i64::try_from(file.mtime_ns / 1_000_000_000).unwrap_or(i64::MAX);
    Session {
        provider,
        session_id: terminal_safe(&session_id),
        title: title.map(|title| bounded_display_text(&title)),
        title_source,
        first_prompt: accumulator
            .first_prompt
            .map(|prompt| bounded_display_text(&prompt)),
        cwd: accumulator.cwd.map(|cwd| {
            terminal_safe(&normalize_path(std::path::Path::new(&cwd)).to_string_lossy())
        }),
        git_branch: accumulator.git_branch.map(|branch| clean_text(&branch)),
        started_at: accumulator.started_at,
        updated_at: accumulator.updated_at.unwrap_or(fallback_time),
        transcript_path: terminal_safe(&file.path.to_string_lossy()),
        conversation: accumulator.conversation,
    }
}

fn choose_title(
    custom: Option<(String, &'static str)>,
    generated: Option<(String, &'static str)>,
    legacy: Option<(String, &'static str)>,
    prompt: Option<String>,
) -> (Option<String>, Option<String>) {
    custom
        .or(generated)
        .or(legacy)
        .or_else(|| prompt.map(|title| (title, "prompt")))
        .map(|(title, source)| (Some(bounded_display_text(&title)), Some(source.to_owned())))
        .unwrap_or((None, None))
}

fn first_text(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(key).and_then(Value::as_str))
        .map(bounded_display_text)
        .filter(|text| !text.is_empty())
}

fn text_value<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter()
        .try_fold(value, |current, key| current.get(key))?
        .as_str()
}

fn is_noninteractive_source(value: &Value) -> bool {
    let source = value
        .get("entrypoint")
        .or_else(|| value.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    source.starts_with("sdk")
        || matches!(
            source.as_str(),
            "non-interactive" | "noninteractive" | "print"
        )
}

fn codex_source_excluded(source: Option<&Value>) -> bool {
    match source {
        Some(Value::String(source)) => {
            matches!(
                source.to_ascii_lowercase().as_str(),
                "exec" | "subagent" | "spawned"
            )
        }
        Some(Value::Object(source)) => source.keys().any(|key| {
            matches!(
                key.to_ascii_lowercase().as_str(),
                "exec" | "subagent" | "spawned"
            )
        }),
        _ => false,
    }
}

fn extract_content(content: Option<&Value>, user: bool) -> String {
    let Some(content) = content else {
        return String::new();
    };
    let mut parts = Vec::new();
    match content {
        Value::String(text) => {
            if !user || !injected_user_text(text) {
                parts.push(text.as_str());
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                let kind = block.get("type").and_then(Value::as_str).unwrap_or("text");
                if !matches!(kind, "text" | "input_text" | "output_text") {
                    continue;
                }
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && (!user || !injected_user_text(text))
                {
                    parts.push(text);
                }
            }
        }
        _ => {}
    }
    clean_text(&parts.join(" "))
}

fn injected_user_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("<system-reminder")
        || lower.starts_with("<command-name>")
        || lower.starts_with("<command-message>")
        || lower.starts_with("<command-args>")
        || lower.starts_with("<command-caveat>")
        || lower.starts_with("<local-command")
        || lower.starts_with("<memory>")
        || lower.starts_with("# agents.md instructions")
        || lower.starts_with("# claude.md instructions")
        || lower.starts_with("<environment_context>")
        || lower.starts_with("<user_instructions>")
        || (lower.contains("<instructions>")
            && (lower.contains("agents.md") || lower.contains("claude.md")))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn file(path: &std::path::Path, provider: Provider) -> TranscriptFile {
        TranscriptFile {
            provider,
            path: path.to_path_buf(),
            size: fs::metadata(path).unwrap().len(),
            mtime_ns: 1_700_000_000_000_000_000,
        }
    }

    #[test]
    fn parses_claude_and_discards_wrappers_and_tools() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("abc.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"user\",\"cwd\":\"/work\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"<system-reminder>secret needle</system-reminder>\"},{\"type\":\"text\",\"text\":\"Fix the parser\"}]}}\n",
                "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"hidden\"},{\"type\":\"text\",\"text\":\"Done now\"},{\"type\":\"tool_use\",\"name\":\"Read\"}]}}\n",
                "{bad final"
            ),
        )
        .unwrap();
        let session = parse(&file(&path, Provider::Claude), &HashMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(session.session_id, "abc");
        assert_eq!(session.first_prompt.as_deref(), Some("Fix the parser"));
        assert!(session.conversation.contains("Done now"));
        assert!(!session.conversation.contains("needle"));
        assert!(!session.conversation.contains("hidden"));
    }

    fn cortex_transcript(dir: &std::path::Path, id: &str, sidecar: &str) -> std::path::PathBuf {
        let path = dir.join(format!("{id}.history.jsonl"));
        fs::write(
            &path,
            concat!(
                "{\"id\":\"1\",\"role\":\"user\",\"user_sent_time\":\"2026-12-08T18:00:00Z\",\"content\":[",
                "{\"type\":\"text\",\"text\":\"<system-reminder>secret needle</system-reminder>\"},",
                "{\"type\":\"text\",\"text\":\"Fix the cortex parser\",\"is_user_prompt\":true}]}\n",
                "{\"id\":\"2\",\"role\":\"assistant\",\"created_on\":1796752830000,\"content\":[",
                "{\"type\":\"thinking\",\"thinking\":\"hidden\"},",
                "{\"type\":\"text\",\"text\":\"Parser fixed\"},",
                "{\"type\":\"tool_use\",\"name\":\"read\",\"input\":{\"path\":\"tooly\"}}]}\n",
                "{\"id\":\"3\",\"role\":\"user\",\"user_sent_time\":\"2026-12-08T18:01:00Z\",\"content\":[",
                "{\"type\":\"tool_result\",\"content\":\"tool output\"}]}\n",
            ),
        )
        .unwrap();
        fs::write(dir.join(format!("{id}.json")), sidecar).unwrap();
        path
    }

    #[test]
    fn parses_cortex_prompts_titles_and_metadata() {
        let temp = tempdir().unwrap();
        let path = cortex_transcript(
            temp.path(),
            "c0ffee",
            r#"{"title":"Cortex parsing","working_directory":"/work","git_branch":"main"}"#,
        );
        let session = parse(&file(&path, Provider::Cortex), &HashMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(session.provider, Provider::Cortex);
        assert_eq!(session.session_id, "c0ffee");
        assert_eq!(session.title.as_deref(), Some("Cortex parsing"));
        assert_eq!(session.title_source.as_deref(), Some("ai"));
        assert_eq!(
            session.first_prompt.as_deref(),
            Some("Fix the cortex parser")
        );
        assert_eq!(session.cwd.as_deref(), Some("/work"));
        assert_eq!(session.git_branch.as_deref(), Some("main"));
        assert_eq!(session.started_at, Some(1_796_752_800));
        assert_eq!(session.updated_at, 1_796_752_860);
        assert!(session.conversation.contains("Parser fixed"));
        for hidden in ["needle", "hidden", "tooly", "tool output"] {
            assert!(!session.conversation.contains(hidden), "{hidden}");
        }
    }

    #[test]
    fn parses_pi_sessions_names_and_conversation() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("2026-12-09T18-00-00-000Z_d4c25f0d.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"session\",\"version\":3,\"id\":\"d4c25f0d\",\"timestamp\":\"2026-12-09T18:00:00.000Z\",\"cwd\":\"/work\"}\n",
                "{\"type\":\"message\",\"id\":\"a1\",\"parentId\":null,\"timestamp\":\"2026-12-09T18:00:01.000Z\",\"message\":{\"role\":\"system\",\"content\":\"system secret\"}}\n",
                "{\"type\":\"message\",\"id\":\"b2\",\"parentId\":\"a1\",\"timestamp\":\"2026-12-09T18:00:02.000Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"image\",\"data\":\"x\"},{\"type\":\"text\",\"text\":\"Fix the pi parser\"}]}}\n",
                "{\"type\":\"message\",\"id\":\"c3\",\"parentId\":\"b2\",\"timestamp\":\"2026-12-09T18:00:03.000Z\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"hidden\"},{\"type\":\"text\",\"text\":\"Parser fixed\"},{\"type\":\"toolCall\",\"name\":\"bash\",\"arguments\":{\"command\":\"tooly\"}}]}}\n",
                "{\"type\":\"message\",\"id\":\"d4\",\"parentId\":\"c3\",\"timestamp\":\"2026-12-09T18:00:04.000Z\",\"message\":{\"role\":\"toolResult\",\"content\":[{\"type\":\"text\",\"text\":\"tool output\"}]}}\n",
                "{\"type\":\"session_info\",\"id\":\"e5\",\"parentId\":\"d4\",\"timestamp\":\"2026-12-09T18:00:05.000Z\",\"name\":\"First name\"}\n",
                "{\"type\":\"session_info\",\"id\":\"f6\",\"parentId\":\"e5\",\"timestamp\":\"2026-12-09T18:01:00.000Z\",\"name\":\"Pi parsing\"}\n",
            ),
        )
        .unwrap();
        let session = parse(&file(&path, Provider::Pi), &HashMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(session.provider, Provider::Pi);
        assert_eq!(session.session_id, "d4c25f0d");
        assert_eq!(session.title.as_deref(), Some("Pi parsing"));
        assert_eq!(session.title_source.as_deref(), Some("custom"));
        assert_eq!(session.first_prompt.as_deref(), Some("Fix the pi parser"));
        assert_eq!(session.cwd.as_deref(), Some("/work"));
        assert_eq!(session.started_at, Some(1_796_839_200));
        assert_eq!(session.updated_at, 1_796_839_260);
        assert!(session.conversation.contains("Parser fixed"));
        for hidden in ["system secret", "hidden", "tooly", "tool output"] {
            assert!(!session.conversation.contains(hidden), "{hidden}");
        }
    }

    // Without a header the id comes from the file name; without a prompt the
    // session has nothing to search and is skipped.
    #[test]
    fn pi_falls_back_to_the_file_name_id_and_skips_empty_sessions() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("2026-12-09T18-00-00-000Z_from-name.jsonl");
        fs::write(
            &path,
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"Hello\"}}\n",
        )
        .unwrap();
        let session = parse(&file(&path, Provider::Pi), &HashMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(session.session_id, "from-name");
        assert_eq!(session.title_source.as_deref(), Some("prompt"));

        let empty = temp.path().join("2026-12-09T18-00-00-000Z_empty.jsonl");
        fs::write(
            &empty,
            "{\"type\":\"session\",\"id\":\"empty\",\"cwd\":\"/w\"}\n",
        )
        .unwrap();
        assert!(
            parse(&file(&empty, Provider::Pi), &HashMap::new())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn cortex_placeholder_title_falls_back_to_the_prompt() {
        let temp = tempdir().unwrap();
        let path = cortex_transcript(
            temp.path(),
            "c0ffee",
            r#"{"title":"Chat for session: c0ffee"}"#,
        );
        let session = parse(&file(&path, Provider::Cortex), &HashMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(session.title.as_deref(), Some("Fix the cortex parser"));
        assert_eq!(session.title_source.as_deref(), Some("prompt"));
        assert_eq!(session.cwd, None);
    }

    #[test]
    fn cortex_subagent_conversations_are_skipped() {
        let temp = tempdir().unwrap();
        let path = cortex_transcript(temp.path(), "c0ffee", r#"{"session_type":"subagent"}"#);
        assert!(
            parse(&file(&path, Provider::Cortex), &HashMap::new())
                .unwrap()
                .is_none()
        );
    }

    // A conversation with no typed prompt (only injected context) is not a
    // session anyone could have started, so it is skipped like an empty one.
    #[test]
    fn cortex_without_a_typed_prompt_is_skipped() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("c0ffee.history.jsonl");
        fs::write(
            &path,
            "{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"injected only\"}]}\n",
        )
        .unwrap();
        assert!(
            parse(&file(&path, Provider::Cortex), &HashMap::new())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn caps_multibyte_prompt_and_provider_title_but_keeps_full_conversation() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("long.jsonl");
        let title = format!("{}title-tail", "🦀".repeat(240));
        let prompt = format!("{}prompt-tail", "界".repeat(240));
        let transcript = [
            serde_json::json!({"type": "custom-title", "customTitle": title}),
            serde_json::json!({
                "type": "user",
                "message": {"role": "user", "content": prompt}
            }),
        ];
        fs::write(
            &path,
            format!(
                "{}\n",
                transcript
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        )
        .unwrap();

        let session = parse(&file(&path, Provider::Claude), &HashMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(
            session.title.as_deref(),
            Some(format!("{}…", "🦀".repeat(240)).as_str())
        );
        assert_eq!(
            session.first_prompt.as_deref(),
            Some(format!("{}…", "界".repeat(240)).as_str())
        );
        assert!(session.conversation.ends_with("prompt-tail"));
        assert!(session.conversation.chars().count() > 240);
    }

    #[test]
    fn parses_codex_metadata_and_response_messages() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("rollout-x.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-02-01T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"thread-1\",\"cwd\":\"/work\",\"source\":\"cli\",\"git\":{\"branch\":\"main\"}}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"Ship it\"}]}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"ignore me\"}}\n"
            ),
        )
        .unwrap();
        let mut titles = HashMap::new();
        titles.insert("thread-1".to_owned(), "Release work".to_owned());
        let session = parse(&file(&path, Provider::Codex), &titles)
            .unwrap()
            .unwrap();
        assert_eq!(session.title.as_deref(), Some("Release work"));
        assert_eq!(session.title_source.as_deref(), Some("index"));
        assert!(!session.conversation.contains("ignore me"));
    }

    #[test]
    fn excludes_codex_exec_sessions() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("rollout-x.jsonl");
        fs::write(
            &path,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"x\",\"source\":\"exec\"}}\n{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hello\"}}\n",
        )
        .unwrap();
        assert!(
            parse(&file(&path, Provider::Codex), &HashMap::new())
                .unwrap()
                .is_none()
        );
    }
}
