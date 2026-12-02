//! SessionManager: append-only JSONL tree with leaf tracking, branching,
//! context building, and pi-compatible on-disk layout.

use super::entry::{
    EntryBase, SESSION_VERSION, SessionEntry, SessionHeader, iso_now, new_entry_id,
};
use anyhow::{Context as _, Result};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use super_agent::{AgentMessage, BranchSummaryMessage, CompactionSummaryMessage, CustomMessage};
use super_ai::{Model, ThinkingLevel, Usage};

pub struct SessionManager {
    header: SessionHeader,
    entries: Vec<SessionEntry>,
    index: HashMap<String, usize>,
    leaf_id: Option<String>,
    context_revision: u64,
    file: Option<PathBuf>,
    append_file: Option<File>,
    session_dir: PathBuf,
    cwd: PathBuf,
}

/// Slug a working directory the way pi does: `/a/b` -> `--a-b--`.
pub fn cwd_slug(cwd: &Path) -> String {
    // A canonical Windows path's `\\?\` cannot be in a folder's name.
    let s = super_agent::tools::path::without_verbatim_prefix(cwd)
        .display()
        .to_string()
        .replace(['/', '\\', ':'], "-");
    format!("-{s}-")
}

/// The folder that holds the stored sessions of the children the session
/// stored in `session_file` started: `<file without .jsonl>/agents`. A
/// child's own children are in its folder in the same way, so the folders
/// nest like the agents do.
pub fn agents_dir(session_file: &Path) -> PathBuf {
    session_file.with_extension("").join("agents")
}

/// Whether the session stored in `session_file` has a stored child in its
/// folder of agents.
fn has_stored_children(session_file: &Path) -> bool {
    std::fs::read_dir(agents_dir(session_file)).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("jsonl"))
    })
}

/// The folder that holds the scripts and run journals of the workflows the
/// session stored in `session_file` ran: `<file without .jsonl>/workflows`,
/// beside its folder of agents.
pub fn workflows_dir(session_file: &Path) -> PathBuf {
    session_file.with_extension("").join("workflows")
}

/// `customType` of the entry that makes a session a child of another: what
/// the child is for, and who started it.
pub const SUBAGENT_ENTRY: &str = "subagent";

/// `entries` without the session's own state ([`crate::stored_state`]), for
/// a fork: an entry whose parent was left out hangs from that parent's
/// parent instead, and so does the leaf.
fn without_state_entries(
    entries: Vec<SessionEntry>,
    leaf: Option<String>,
) -> (Vec<SessionEntry>, Option<String>) {
    let mut replaced: HashMap<String, Option<String>> = HashMap::new();
    let resolve = |replaced: &HashMap<String, Option<String>>, mut id: Option<String>| {
        while let Some(parent) = id.as_ref().and_then(|id| replaced.get(id)) {
            id = parent.clone();
        }
        id
    };
    let mut kept = Vec::with_capacity(entries.len());
    for mut entry in entries {
        let parent = resolve(&replaced, entry.parent_id().map(str::to_string));
        if crate::stored_state::is_state_entry(&entry) {
            replaced.insert(entry.id().to_string(), parent);
            continue;
        }
        entry.base_mut().parent_id = parent;
        kept.push(entry);
    }
    let leaf = resolve(&replaced, leaf);
    (kept, leaf)
}

pub fn default_session_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".super/agent/sessions")
}

#[derive(Debug, Clone)]
pub struct SessionListing {
    pub path: PathBuf,
    pub id: String,
    pub name: Option<String>,
    pub first_message: Option<String>,
    pub cwd: String,
    pub modified: std::time::SystemTime,
    pub entry_count: usize,
}

impl SessionManager {
    // ----- creation -----------------------------------------------------

    pub fn create(cwd: &Path, session_dir: Option<PathBuf>) -> Result<Self> {
        let session_dir = session_dir.unwrap_or_else(default_session_dir);
        let mut manager = Self::in_memory(cwd);
        manager.session_dir = session_dir;
        manager.assign_new_file()?;
        Ok(manager)
    }

    pub fn in_memory(cwd: &Path) -> Self {
        SessionManager {
            header: SessionHeader {
                entry_type: "session".into(),
                version: SESSION_VERSION,
                id: uuid::Uuid::new_v4().to_string(),
                timestamp: iso_now(),
                cwd: cwd.display().to_string(),
                parent_session: None,
                extra: Map::new(),
            },
            entries: Vec::new(),
            index: HashMap::new(),
            leaf_id: None,
            context_revision: 0,
            file: None,
            append_file: None,
            session_dir: default_session_dir(),
            cwd: cwd.to_path_buf(),
        }
    }

    /// Restore an in-memory session from entries managed by an SDK caller.
    pub fn in_memory_with_entries(cwd: &Path, entries: Vec<SessionEntry>) -> Self {
        let mut manager = Self::in_memory(cwd);
        for entry in entries {
            manager.insert_entry(entry);
        }
        manager.leaf_id = manager.entries.last().map(|entry| entry.id().to_string());
        manager
    }

    /// An in-memory copy of a session another process writes, such as one
    /// the SUPER daemon hosts: it keeps that session's id and never writes.
    /// [`absorb`](Self::absorb) adds what the other process appends later.
    pub fn mirror(
        session_id: &str,
        cwd: &Path,
        entries: Vec<SessionEntry>,
        leaf_id: Option<String>,
    ) -> Self {
        let mut manager = Self::in_memory_with_entries(cwd, Vec::new());
        manager.header.id = session_id.to_string();
        manager.absorb(entries, leaf_id);
        manager
    }

    /// Add entries another process appended to this session, skipping the
    /// ones already here, and move the leaf to `leaf_id` when it is known.
    /// Nothing is written to disk.
    pub fn absorb(&mut self, entries: Vec<SessionEntry>, leaf_id: Option<String>) {
        for entry in entries {
            if !self.index.contains_key(entry.id()) {
                self.insert_entry(entry);
            }
        }
        let leaf = leaf_id
            .filter(|id| self.index.contains_key(id))
            .or_else(|| self.entries.last().map(|entry| entry.id().to_string()));
        if leaf != self.leaf_id {
            self.leaf_id = leaf;
            self.context_revision = self.context_revision.wrapping_add(1);
        }
    }

    pub fn open(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("open session {}", path.display()))?;
        let needs_trailing_newline = !text.is_empty() && !text.ends_with('\n');
        let mut lines = text.lines().filter(|l| !l.trim().is_empty());
        let header_line = lines.next().context("empty session file")?;
        let header: SessionHeader =
            serde_json::from_str(header_line).context("parse session header")?;
        let cwd = PathBuf::from(&header.cwd);
        let mut manager = SessionManager {
            header,
            entries: Vec::new(),
            index: HashMap::new(),
            leaf_id: None,
            context_revision: 0,
            file: Some(path.to_path_buf()),
            append_file: None,
            session_dir: path
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(default_session_dir),
            cwd,
        };
        let mut all_entries_valid = true;
        for line in lines {
            match serde_json::from_str::<SessionEntry>(line) {
                Ok(entry) => manager.insert_entry(entry),
                Err(err) => {
                    all_entries_valid = false;
                    eprintln!("warning: skipping malformed session line: {err}");
                }
            }
        }
        manager.leaf_id = manager.entries.last().map(|e| e.id().to_string());
        if needs_trailing_newline && all_entries_valid {
            let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
            file.write_all(b"\n")?;
        }
        manager.reopen_append_file()?;
        Ok(manager)
    }

    pub fn continue_recent(cwd: &Path, session_dir: Option<PathBuf>) -> Result<Self> {
        let dir = session_dir.clone().unwrap_or_else(default_session_dir);
        let listings = Self::list(cwd, &dir)?;
        match listings.first() {
            Some(listing) => Self::open(&listing.path),
            None => Self::create(cwd, session_dir),
        }
    }

    pub fn create_sibling(&self) -> Result<Self> {
        if self.is_persisted() {
            Self::create(&self.cwd, Some(self.session_dir.clone()))
        } else {
            let mut manager = Self::in_memory(&self.cwd);
            manager.session_dir = self.session_dir.clone();
            Ok(manager)
        }
    }

    /// Create a child session in the same working directory, stored in this
    /// session's folder of agents under its own id.
    pub fn create_child(&self) -> Result<Self> {
        self.create_child_named(None, &self.cwd.clone())
    }

    /// Create a child session working in `cwd`. A stored session keeps its
    /// children in its folder of agents ([`agents_dir`]), as
    /// `<name>.jsonl`, or under the child's own id when `name` is `None`;
    /// the listings of stored sessions never reach into it. A child of an
    /// in-memory session is in memory too.
    pub fn create_child_named(&self, name: Option<&str>, cwd: &Path) -> Result<Self> {
        let mut manager = Self::in_memory(cwd);
        manager.session_dir = self.session_dir.clone();
        manager.header.parent_session = Some(
            self.file
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| format!("session:{}", self.header.id)),
        );
        if let Some(file) = &self.file {
            let name = match name {
                Some(name) => name.to_string(),
                None => manager.header.id.clone(),
            };
            if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
                anyhow::bail!("'{name}' cannot name a child session file");
            }
            manager.file = Some(agents_dir(file).join(format!("{name}.jsonl")));
        }
        Ok(manager)
    }

    /// The stored sessions of the children this session started, from its
    /// folder of agents, in no particular order. Empty for an in-memory
    /// session.
    pub fn stored_children(&self) -> Vec<PathBuf> {
        let Some(file) = &self.file else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(agents_dir(file)) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().and_then(|e| e.to_str()) == Some("jsonl") && path.is_file()
            })
            .collect()
    }

    /// Fork: copy the source session's entries into a new file for `cwd`.
    pub fn fork_from(source: &Path, cwd: &Path, session_dir: Option<PathBuf>) -> Result<Self> {
        let origin = Self::open(source)?;
        let mut manager = Self::create(cwd, session_dir)?;
        manager.header.parent_session = Some(source.display().to_string());
        let (entries, leaf) = without_state_entries(origin.entries.clone(), origin.leaf_id.clone());
        for entry in entries {
            manager.insert_entry(entry);
        }
        manager.leaf_id = leaf;
        manager.rewrite_file()?;
        Ok(manager)
    }

    /// Copy one active branch into a new session file.
    ///
    /// `through` selects the last entry to inspect. When `include_through` is
    /// false, the new session ends at that entry's parent. This lets an
    /// interactive caller put a selected user message back in the editor.
    pub fn fork_active_branch(&self, through: Option<&str>, include_through: bool) -> Result<Self> {
        if let Some(entry_id) = through
            && self.get_entry(entry_id).is_none()
        {
            anyhow::bail!("unknown entry id {entry_id}");
        }

        let mut branch = self.branch_entries(through);
        if !include_through && through.is_some() {
            branch.pop();
        }

        let mut manager = self.create_sibling()?;
        manager.header.parent_session = self.file.as_ref().map(|path| path.display().to_string());
        manager.entries.clear();
        manager.index.clear();
        manager.leaf_id = None;
        let leaf = branch.last().map(|entry| entry.id().to_string());
        let branch: Vec<SessionEntry> = branch.into_iter().cloned().collect();
        let (branch, leaf) = without_state_entries(branch, leaf);
        for entry in branch {
            manager.insert_entry(entry);
        }
        manager.leaf_id = leaf;
        manager.rewrite_file()?;
        Ok(manager)
    }

    // ----- listing ------------------------------------------------------

    pub fn list(cwd: &Path, session_dir: &Path) -> Result<Vec<SessionListing>> {
        let dir = session_dir.join(cwd_slug(cwd));
        let mut out = Self::list_dir(&dir)?;
        out.sort_by_key(|listing| std::cmp::Reverse(listing.modified));
        Ok(out)
    }

    pub fn list_all(session_dir: &Path) -> Result<Vec<SessionListing>> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(session_dir) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    out.extend(Self::list_dir(&entry.path())?);
                }
            }
        }
        out.sort_by_key(|listing| std::cmp::Reverse(listing.modified));
        Ok(out)
    }

    fn list_dir(dir: &Path) -> Result<Vec<SessionListing>> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(out);
        };
        for file in entries.flatten() {
            let path = file.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(listing) = Self::peek(&path) {
                out.push(listing);
            }
        }
        Ok(out)
    }

    /// The header, the file's first non-empty line.
    fn read_header(reader: &mut impl BufRead) -> Option<SessionHeader> {
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).ok()? == 0 {
                return None;
            }
            if !line.trim().is_empty() {
                return serde_json::from_str(&line).ok();
            }
        }
    }

    /// Whether the session file at `path` is an agent's (it has a
    /// `subagent` entry): a child of another session, which is opened
    /// through that session and is no session of its own.
    pub fn is_agent_session(path: &Path) -> bool {
        let Ok(file) = File::open(path) else {
            return false;
        };
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .any(|line| {
                line.contains("\"subagent\"")
                    && serde_json::from_str::<Value>(&line).is_ok_and(|value| {
                        value["type"] == "custom" && value["customType"] == SUBAGENT_ENTRY
                    })
            })
    }

    /// `Err` for the file of an agent ([`is_agent_session`](Self::is_agent_session)),
    /// which a user opens or forks through the session that started it.
    pub fn refuse_agent_session(path: &Path) -> Result<()> {
        if Self::is_agent_session(path) {
            anyhow::bail!(
                "{} is the session of an agent, not a session of its own; open the session that started it.",
                path.display()
            );
        }
        Ok(())
    }

    /// Cheap listing: header + scan for name/first user message. A child
    /// session is no session of its own and is not listed: one stored next
    /// to the sessions, as children were before they had a folder of their
    /// own, is known by its `subagent` entry.
    fn peek(path: &Path) -> Option<SessionListing> {
        let mut reader = BufReader::new(File::open(path).ok()?);
        let header = Self::read_header(&mut reader)?;
        let mut line = String::new();
        let mut name = None;
        let mut first_message = None;
        let mut entry_count = 0usize;
        loop {
            line.clear();
            if reader.read_line(&mut line).ok()? == 0 {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            entry_count += 1;
            if line.contains("\"subagent\"")
                && let Ok(v) = serde_json::from_str::<Value>(&line)
                && v["type"] == "custom"
                && v["customType"] == SUBAGENT_ENTRY
            {
                return None;
            }
            if name.is_none()
                && line.contains("\"session_info\"")
                && let Ok(v) = serde_json::from_str::<Value>(&line)
                && v["type"] == "session_info"
            {
                name = v["name"].as_str().map(String::from);
            }
            if first_message.is_none()
                && line.contains("\"message\"")
                && let Ok(v) = serde_json::from_str::<Value>(&line)
                && v["type"] == "message"
                && v["message"]["role"] == "user"
            {
                // What the user typed, where the content is what the
                // session made of it.
                let content = &v["message"]["content"];
                let text = v["message"]["typed"]
                    .as_str()
                    .or_else(|| content.as_str())
                    .map(String::from)
                    .or_else(|| {
                        content
                            .as_array()
                            .and_then(|a| a.iter().find(|b| b["type"] == "text"))
                            .and_then(|b| b["text"].as_str().map(String::from))
                    });
                first_message = text.map(|t| t.chars().take(120).collect());
            }
        }
        // A session without entries is listed only when it started agents,
        // such as a `/loop` job before anything was said in it.
        if entry_count == 0 && !has_stored_children(path) {
            return None;
        }
        let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
        Some(SessionListing {
            path: path.to_path_buf(),
            id: header.id,
            name,
            first_message,
            cwd: header.cwd,
            modified,
            entry_count,
        })
    }

    /// Find a session file by partial UUID across all projects, the newest
    /// when several match. Unlike the listings it also finds a file that has
    /// only its header (see [`persist_header`](Self::persist_header)): an id
    /// names that session as much as any other.
    pub fn find_by_id(session_dir: &Path, partial: &str) -> Result<Option<PathBuf>> {
        let mut found: Option<(std::time::SystemTime, PathBuf)> = None;
        let Ok(projects) = std::fs::read_dir(session_dir) else {
            return Ok(None);
        };
        for project in projects.flatten() {
            let Ok(files) = std::fs::read_dir(project.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let Some(header) = File::open(&path)
                    .ok()
                    .and_then(|file| Self::read_header(&mut BufReader::new(file)))
                else {
                    continue;
                };
                if !header.id.starts_with(partial) {
                    continue;
                }
                let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified()) else {
                    continue;
                };
                if found.as_ref().is_none_or(|(newest, _)| modified > *newest) {
                    found = Some((modified, path));
                }
            }
        }
        Ok(found.map(|(_, path)| path))
    }

    // ----- appends ------------------------------------------------------

    fn make_base(&self) -> EntryBase {
        EntryBase {
            id: new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: iso_now(),
        }
    }

    pub fn append_message(&mut self, message: AgentMessage) -> Result<String> {
        self.append_entry(|base| SessionEntry::Message {
            base,
            message,
            extra: Map::new(),
        })
    }

    pub fn append_messages_with_session_info<I>(&mut self, messages: I, name: &str) -> Result<()>
    where
        I: IntoIterator<Item = AgentMessage>,
    {
        let mut parent_id = self.leaf_id.clone();
        let mut entries = Vec::new();
        for message in messages {
            let entry = SessionEntry::Message {
                base: EntryBase {
                    id: new_entry_id(),
                    parent_id: parent_id.clone(),
                    timestamp: iso_now(),
                },
                message,
                extra: Map::new(),
            };
            parent_id = Some(entry.id().to_string());
            entries.push(entry);
        }
        entries.push(SessionEntry::SessionInfo {
            base: EntryBase {
                id: new_entry_id(),
                parent_id,
                timestamp: iso_now(),
            },
            name: Some(name.to_string()),
            extra: Map::new(),
        });
        self.append_entries(entries)
    }

    fn append_entries(&mut self, entries: Vec<SessionEntry>) -> Result<()> {
        let mut lines = String::new();
        for entry in &entries {
            lines.push_str(&serde_json::to_string(&entry)?);
            lines.push('\n');
        }
        if !lines.is_empty() {
            self.append_lines(&lines)?;
        }
        for entry in entries {
            self.leaf_id = Some(entry.id().to_string());
            self.insert_entry(entry);
        }
        Ok(())
    }

    pub fn append_model_change(&mut self, provider: &str, model_id: &str) -> Result<String> {
        let (provider, model_id) = (provider.to_string(), model_id.to_string());
        self.append_entry(|base| SessionEntry::ModelChange {
            base,
            provider,
            model_id,
            extra: Map::new(),
        })
    }

    pub fn append_thinking_level_change(&mut self, level: ThinkingLevel) -> Result<String> {
        self.append_entry(|base| SessionEntry::ThinkingLevelChange {
            base,
            thinking_level: level,
            extra: Map::new(),
        })
    }

    pub fn append_usage(
        &mut self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: Usage,
        note: Option<String>,
    ) -> Result<String> {
        let (kind, provider, model) = (kind.to_string(), provider.to_string(), model.to_string());
        self.append_entry(|base| SessionEntry::Usage {
            base,
            kind,
            provider,
            model,
            usage,
            note,
            extra: Map::new(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_compaction(
        &mut self,
        summary: String,
        tokens_before: u64,
        retained_tail: Vec<AgentMessage>,
        usage: Option<Usage>,
        details: Option<Value>,
    ) -> Result<String> {
        self.append_entry(|base| SessionEntry::Compaction {
            base,
            summary,
            tokens_before,
            first_kept_entry_id: None,
            retained_tail: Some(retained_tail),
            usage,
            details,
            extra: Map::new(),
        })
    }

    pub fn append_session_info(&mut self, name: &str) -> Result<String> {
        let name = name.to_string();
        self.append_entry(|base| SessionEntry::SessionInfo {
            base,
            name: Some(name),
            extra: Map::new(),
        })
    }

    pub fn append_label(&mut self, target_id: &str, label: Option<String>) -> Result<String> {
        let target_id = target_id.to_string();
        self.append_entry(|base| SessionEntry::Label {
            base,
            target_id,
            label,
            extra: Map::new(),
        })
    }

    pub fn append_custom(&mut self, custom_type: &str, data: Option<Value>) -> Result<String> {
        let custom_type = custom_type.to_string();
        self.append_entry(|base| SessionEntry::Custom {
            base,
            custom_type,
            data,
            extra: Map::new(),
        })
    }

    fn append_entry(&mut self, make: impl FnOnce(EntryBase) -> SessionEntry) -> Result<String> {
        let entry = make(self.make_base());
        let id = entry.id().to_string();
        self.append_entries(vec![entry])?;
        Ok(id)
    }

    fn insert_entry(&mut self, entry: SessionEntry) {
        self.index
            .insert(entry.id().to_string(), self.entries.len());
        self.entries.push(entry);
        self.context_revision = self.context_revision.wrapping_add(1);
    }

    /// Write the session file now, header first, instead of with the first
    /// entry. A host that hands a new session to clients before anything is
    /// said in it (the daemon) calls this, so the session can be stopped and
    /// resumed by id while it is still empty. Listings keep skipping a file
    /// without entries. Nothing happens for an in-memory session or a file
    /// that is open already.
    pub fn persist_header(&mut self) -> Result<()> {
        if self.file.is_none() || self.append_file.is_some() {
            return Ok(());
        }
        self.append_lines("")
    }

    fn append_lines(&mut self, lines: &str) -> Result<()> {
        if self.file.is_none() {
            return Ok(());
        }
        if self.append_file.is_none() {
            let path = self.file.as_ref().expect("a persisted session has a path");
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let is_new = !path.exists();
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            if is_new {
                writeln!(file, "{}", serde_json::to_string(&self.header)?)?;
            }
            self.append_file = Some(file);
        }
        let file = self
            .append_file
            .as_mut()
            .expect("a persisted session has an append file");
        file.write_all(lines.as_bytes())?;
        file.flush()?;
        file.sync_data()?;
        Ok(())
    }

    fn reopen_append_file(&mut self) -> Result<()> {
        self.append_file = match &self.file {
            Some(path) => Some(std::fs::OpenOptions::new().append(true).open(path)?),
            None => None,
        };
        Ok(())
    }

    fn assign_new_file(&mut self) -> Result<()> {
        let dir = self.session_dir.join(cwd_slug(&self.cwd));
        let stamp = chrono::Utc::now().format("%Y-%m-%d-%H-%M-%S");
        let path = dir.join(format!("{stamp}_{}.jsonl", self.header.id));
        self.file = Some(path);
        Ok(())
    }

    /// Rewrite the whole file (header + entries). Used at creation and fork.
    fn rewrite_file(&mut self) -> Result<()> {
        let Some(path) = self.file.clone() else {
            return Ok(());
        };
        if self.entries.is_empty() && !path.exists() {
            return Ok(());
        }
        self.append_file = None;
        let mut out = serde_json::to_string(&self.header)?;
        out.push('\n');
        for entry in &self.entries {
            out.push_str(&serde_json::to_string(entry)?);
            out.push('\n');
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let parent = path
            .parent()
            .context("session file has no parent directory")?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(out.as_bytes())?;
        temporary.as_file().sync_all()?;
        temporary.persist(&path).map_err(|error| error.error)?;
        self.reopen_append_file()?;
        Ok(())
    }

    // ----- tree ---------------------------------------------------------

    pub fn get_entry(&self, id: &str) -> Option<&SessionEntry> {
        self.index.get(id).map(|&i| &self.entries[i])
    }

    pub fn entries(&self) -> &[SessionEntry] {
        &self.entries
    }

    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    /// Monotonic value for cache invalidation after context or tree changes.
    pub fn context_revision(&self) -> u64 {
        self.context_revision
    }

    /// Move the leaf to an earlier entry (in-place branching).
    pub fn branch(&mut self, entry_id: &str) -> Result<()> {
        if self.get_entry(entry_id).is_none() {
            anyhow::bail!("unknown entry id {entry_id}");
        }
        self.leaf_id = Some(entry_id.to_string());
        self.context_revision = self.context_revision.wrapping_add(1);
        Ok(())
    }

    /// Reset the leaf to before any entries.
    pub fn reset_leaf(&mut self) {
        self.leaf_id = None;
        self.context_revision = self.context_revision.wrapping_add(1);
    }

    /// Branch to `entry_id` and record a summary of the abandoned path.
    pub fn branch_with_summary(
        &mut self,
        entry_id: Option<&str>,
        from_id: &str,
        summary: String,
        usage: Option<Usage>,
        details: Option<Value>,
    ) -> Result<String> {
        if let Some(entry_id) = entry_id {
            self.branch(entry_id)?;
        } else {
            self.reset_leaf();
        }
        let from_id = from_id.to_string();
        self.append_entry(|base| SessionEntry::BranchSummary {
            base,
            from_id,
            summary,
            usage,
            details,
            extra: Map::new(),
        })
    }

    pub fn children(&self, parent_id: Option<&str>) -> Vec<&SessionEntry> {
        self.entries
            .iter()
            .filter(|e| e.parent_id() == parent_id)
            .collect()
    }

    /// Walk leaf -> root. Returns entries in root-first order.
    pub fn branch_entries(&self, from: Option<&str>) -> Vec<&SessionEntry> {
        let mut out = Vec::new();
        let mut cursor = from.or(self.leaf_id.as_deref()).map(String::from);
        while let Some(id) = cursor {
            let Some(entry) = self.get_entry(&id) else {
                break;
            };
            out.push(entry);
            cursor = entry.parent_id().map(String::from);
        }
        out.reverse();
        out
    }

    /// LLM messages on one branch after an optional common ancestor.
    pub fn branch_messages_after(&self, from: &str, ancestor: Option<&str>) -> Vec<AgentMessage> {
        let path = self.branch_entries(Some(from));
        let start = ancestor
            .and_then(|ancestor| path.iter().position(|entry| entry.id() == ancestor))
            .map_or(0, |position| position + 1);
        let mut messages = Vec::new();
        for entry in &path[start..] {
            match entry {
                SessionEntry::Message { message, .. } => messages.push(message.clone()),
                SessionEntry::Compaction {
                    summary,
                    tokens_before,
                    base,
                    ..
                } => messages.push(AgentMessage::CompactionSummary(CompactionSummaryMessage {
                    summary: summary.clone(),
                    tokens_before: *tokens_before,
                    timestamp: chrono::DateTime::parse_from_rfc3339(&base.timestamp)
                        .map(|time| time.timestamp_millis())
                        .unwrap_or_else(|_| super_ai::now_ms()),
                })),
                SessionEntry::BranchSummary {
                    summary,
                    from_id,
                    base,
                    ..
                } => messages.push(AgentMessage::BranchSummary(BranchSummaryMessage {
                    summary: summary.clone(),
                    from_id: from_id.clone(),
                    timestamp: chrono::DateTime::parse_from_rfc3339(&base.timestamp)
                        .map(|time| time.timestamp_millis())
                        .unwrap_or_else(|_| super_ai::now_ms()),
                })),
                SessionEntry::CustomMessage {
                    custom_type,
                    content,
                    display,
                    details,
                    base,
                    ..
                } => messages.push(AgentMessage::Custom(CustomMessage {
                    custom_type: custom_type.clone(),
                    content: content.clone(),
                    display: *display,
                    details: details.clone(),
                    timestamp: chrono::DateTime::parse_from_rfc3339(&base.timestamp)
                        .map(|time| time.timestamp_millis())
                        .unwrap_or_else(|_| super_ai::now_ms()),
                })),
                _ => {}
            }
        }
        messages
    }

    /// Latest session name on the active path.
    pub fn session_name(&self) -> Option<String> {
        self.branch_entries(None)
            .iter()
            .rev()
            .find_map(|e| match e {
                SessionEntry::SessionInfo { name, .. } => name.clone(),
                _ => None,
            })
    }

    pub fn label_of(&self, target: &str) -> Option<String> {
        // Labels apply tree-wide. Last write wins.
        self.entries
            .iter()
            .rev()
            .find_map(|e| match e {
                SessionEntry::Label {
                    target_id, label, ..
                } if target_id == target => Some(label.clone()),
                _ => None,
            })
            .flatten()
    }

    // ----- context building --------------------------------------------

    /// Active-branch entries with compaction applied: on a compaction with a
    /// retained tail, the checkpoint replaces everything before it.
    pub fn build_context_entries(&self) -> Vec<&SessionEntry> {
        let path = self.branch_entries(None);
        let compaction_pos = path
            .iter()
            .rposition(|e| matches!(e, SessionEntry::Compaction { .. }));
        match compaction_pos {
            Some(pos) => {
                let SessionEntry::Compaction {
                    retained_tail,
                    first_kept_entry_id,
                    ..
                } = path[pos]
                else {
                    unreachable!()
                };
                let mut out: Vec<&SessionEntry> = Vec::new();
                out.push(path[pos]);
                if retained_tail.is_none() {
                    // Legacy: include entries from firstKeptEntryId up to the
                    // compaction entry.
                    if let Some(first_kept) = first_kept_entry_id
                        && let Some(start) = path.iter().position(|e| e.id() == first_kept)
                    {
                        for e in &path[start..pos] {
                            out.push(e);
                        }
                    }
                }
                for e in &path[pos + 1..] {
                    out.push(e);
                }
                out
            }
            None => path,
        }
    }

    /// The messages the conversation's context holds as stored, oldest
    /// first, without copying them: those of the active branch, and after a
    /// compaction the ones it kept. Summaries are not among them.
    pub fn context_messages(&self) -> Vec<&AgentMessage> {
        let mut messages = Vec::new();
        for entry in self.build_context_entries() {
            match entry {
                SessionEntry::Message { message, .. } => messages.push(message),
                SessionEntry::Compaction {
                    retained_tail: Some(tail),
                    ..
                } => messages.extend(tail.iter()),
                _ => {}
            }
        }
        messages
    }

    /// Messages + model + thinking level for the next LLM call.
    pub fn build_session_context(&self) -> SessionContext {
        // Model/thinking come from the full active path.
        let path = self.branch_entries(None);
        let mut model: Option<(String, String)> = None;
        let mut thinking: Option<ThinkingLevel> = None;
        for entry in &path {
            match entry {
                SessionEntry::ModelChange {
                    provider, model_id, ..
                } => {
                    model = Some((provider.clone(), model_id.clone()));
                }
                SessionEntry::ThinkingLevelChange { thinking_level, .. } => {
                    thinking = Some(*thinking_level)
                }
                _ => {}
            }
        }

        let mut messages: Vec<AgentMessage> = Vec::new();
        for entry in self.build_context_entries() {
            match entry {
                SessionEntry::Message { message, .. } => messages.push(message.clone()),
                SessionEntry::Compaction {
                    summary,
                    tokens_before,
                    retained_tail,
                    base,
                    ..
                } => {
                    if !summary.is_empty() {
                        messages.push(AgentMessage::CompactionSummary(CompactionSummaryMessage {
                            summary: summary.clone(),
                            tokens_before: *tokens_before,
                            timestamp: chrono::DateTime::parse_from_rfc3339(&base.timestamp)
                                .map(|t| t.timestamp_millis())
                                .unwrap_or_else(|_| super_ai::now_ms()),
                        }));
                    }
                    if let Some(tail) = retained_tail {
                        messages.extend(tail.iter().cloned());
                    }
                }
                SessionEntry::BranchSummary {
                    summary,
                    from_id,
                    base,
                    ..
                } => {
                    messages.push(AgentMessage::BranchSummary(BranchSummaryMessage {
                        summary: summary.clone(),
                        from_id: from_id.clone(),
                        timestamp: chrono::DateTime::parse_from_rfc3339(&base.timestamp)
                            .map(|t| t.timestamp_millis())
                            .unwrap_or_else(|_| super_ai::now_ms()),
                    }));
                }
                SessionEntry::CustomMessage {
                    custom_type,
                    content,
                    display,
                    details,
                    base,
                    ..
                } => {
                    messages.push(AgentMessage::Custom(CustomMessage {
                        custom_type: custom_type.clone(),
                        content: content.clone(),
                        display: *display,
                        details: details.clone(),
                        timestamp: chrono::DateTime::parse_from_rfc3339(&base.timestamp)
                            .map(|t| t.timestamp_millis())
                            .unwrap_or_else(|_| super_ai::now_ms()),
                    }));
                }
                _ => {}
            }
        }
        SessionContext {
            messages,
            model,
            thinking_level: thinking,
        }
    }

    /// Restore provider-native OpenAI history from the latest compaction on
    /// the active branch. Completed turns from another model are excluded.
    pub fn build_openai_compaction_context(
        &self,
        model: &Model,
    ) -> Option<OpenAICompactionContext> {
        let path = self.branch_entries(None);
        let compaction_pos = path
            .iter()
            .rposition(|entry| matches!(entry, SessionEntry::Compaction { .. }))?;
        let SessionEntry::Compaction {
            details: Some(details),
            ..
        } = path[compaction_pos]
        else {
            return None;
        };
        let remote = details.get("remoteCompaction")?.as_object()?;
        if remote.get("version")?.as_u64()? != 2
            || remote.get("provider")?.as_str()? != "openai-responses-compaction"
            || remote.get("modelKey")?.as_str()?
                != super_ai::api::openai_compaction::model_key(model)
        {
            return None;
        }
        let replacement_history = remote
            .get("replacementHistory")?
            .as_array()?
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str).is_some())
            .cloned()
            .collect::<Vec<_>>();
        if replacement_history.is_empty()
            || !replacement_history
                .iter()
                .any(|item| item["type"] == "compaction")
        {
            return None;
        }

        let mut messages = Vec::new();
        let mut pending = Vec::new();
        for entry in &path[compaction_pos + 1..] {
            let Some(message) = context_message_from_entry(entry) else {
                continue;
            };
            match &message {
                AgentMessage::Assistant(assistant) => {
                    if assistant.provider == model.provider && assistant.model == model.id {
                        messages.append(&mut pending);
                        messages.push(message);
                    } else {
                        pending.clear();
                    }
                }
                _ => pending.push(message),
            }
        }
        // Pending messages are the current unfinished turn. They have not yet
        // received an assistant completion from a possibly different model.
        messages.append(&mut pending);
        Some(OpenAICompactionContext {
            replacement_history,
            messages,
        })
    }

    // ----- info ---------------------------------------------------------

    pub fn header(&self) -> &SessionHeader {
        &self.header
    }

    pub fn session_id(&self) -> &str {
        &self.header.id
    }

    pub fn session_file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Work in `cwd` from now on, for a session whose folder is gone; the
    /// stored header keeps the folder the session was made in.
    pub fn set_cwd(&mut self, cwd: &Path) {
        self.cwd = cwd.to_path_buf();
    }

    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    pub fn is_persisted(&self) -> bool {
        self.file.is_some()
    }

    /// Sum every provider operation recorded in this append-only session.
    pub fn usage_totals(&self) -> Usage {
        let mut totals = Usage::default();
        for entry in &self.entries {
            match entry {
                SessionEntry::Message {
                    message: AgentMessage::Assistant(assistant),
                    ..
                } => totals.add(&assistant.usage),
                SessionEntry::Compaction {
                    usage: Some(usage), ..
                }
                | SessionEntry::BranchSummary {
                    usage: Some(usage), ..
                }
                | SessionEntry::Usage { usage, .. } => totals.add(usage),
                _ => {}
            }
        }
        totals
    }

    /// Serialize the full append-only session file format.
    pub fn to_jsonl(&self) -> Result<String> {
        let mut output = serde_json::to_string(&self.header)?;
        output.push('\n');
        for entry in &self.entries {
            output.push_str(&serde_json::to_string(entry)?);
            output.push('\n');
        }
        Ok(output)
    }
}

#[derive(Debug, Clone)]
pub struct SessionContext {
    pub messages: Vec<AgentMessage>,
    pub model: Option<(String, String)>,
    pub thinking_level: Option<ThinkingLevel>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenAICompactionContext {
    pub replacement_history: Vec<Value>,
    pub messages: Vec<AgentMessage>,
}

fn context_message_from_entry(entry: &SessionEntry) -> Option<AgentMessage> {
    match entry {
        SessionEntry::Message { message, .. } => Some(message.clone()),
        SessionEntry::BranchSummary {
            summary,
            from_id,
            base,
            ..
        } => Some(AgentMessage::BranchSummary(BranchSummaryMessage {
            summary: summary.clone(),
            from_id: from_id.clone(),
            timestamp: entry_timestamp(base),
        })),
        SessionEntry::CustomMessage {
            custom_type,
            content,
            display,
            details,
            base,
            ..
        } => Some(AgentMessage::Custom(CustomMessage {
            custom_type: custom_type.clone(),
            content: content.clone(),
            display: *display,
            details: details.clone(),
            timestamp: entry_timestamp(base),
        })),
        _ => None,
    }
}

fn entry_timestamp(base: &EntryBase) -> i64 {
    chrono::DateTime::parse_from_rfc3339(&base.timestamp)
        .map(|time| time.timestamp_millis())
        .unwrap_or_else(|_| super_ai::now_ms())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use super_ai::{AssistantMessage, ContentBlock, ModelCost, StopReason};

    fn manager() -> SessionManager {
        SessionManager::in_memory(Path::new("/tmp/project"))
    }

    #[test]
    fn a_mirror_keeps_the_id_absorbs_new_entries_once_and_never_writes() {
        let mut source = manager();
        source.append_message(AgentMessage::user("one")).unwrap();
        source.append_model_change("openai", "gpt-test").unwrap();
        let first = source.entries().to_vec();
        let mut mirror = SessionManager::mirror(
            "a1b2c3d4",
            Path::new("/tmp/project"),
            first.clone(),
            source.leaf_id().map(str::to_string),
        );
        assert_eq!(mirror.session_id(), "a1b2c3d4");
        assert!(!mirror.is_persisted());
        assert_eq!(mirror.entries().len(), 2);

        source.append_message(AgentMessage::user("two")).unwrap();
        let revision = mirror.context_revision();
        // The overlap is skipped; only the new entry lands.
        mirror.absorb(
            source.entries().to_vec(),
            source.leaf_id().map(str::to_string),
        );
        assert_eq!(mirror.entries().len(), 3);
        assert_eq!(mirror.leaf_id(), source.leaf_id());
        assert_ne!(mirror.context_revision(), revision);
        assert_eq!(mirror.build_session_context().messages.len(), 2);

        // A leaf the other process moved back is followed.
        let earlier = first[0].id().to_string();
        mirror.absorb(Vec::new(), Some(earlier.clone()));
        assert_eq!(mirror.leaf_id(), Some(earlier.as_str()));
        // An unknown leaf falls back to the newest entry.
        mirror.absorb(Vec::new(), Some("nothere".into()));
        assert_eq!(mirror.leaf_id(), source.leaf_id());
    }

    fn openai_model() -> Model {
        Model {
            id: "gpt-test".into(),
            name: "GPT test".into(),
            api: "openai-responses".into(),
            provider: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            reasoning: true,
            input: vec!["text".into()],
            cost: ModelCost::default(),
            prompt_cache: None,
            context_window: 100_000,
            max_tokens: 1_000,
            compat: None,
            thinking_level_map: BTreeMap::new(),
            headers: BTreeMap::new(),
            sampling_params: Default::default(),
        }
    }

    fn assistant(provider: &str, model: &str, text: &str) -> AgentMessage {
        let mut message = AssistantMessage::empty("openai-responses", provider, model);
        message.content.push(ContentBlock::text(text));
        message.stop_reason = StopReason::Stop;
        AgentMessage::Assistant(message)
    }

    fn remote_details(model: &Model) -> Value {
        super_ai::api::openai_compaction::build_remote_compaction_details(
            model,
            &super_ai::api::openai_compaction::RemoteCompactionResult {
                replacement_history: vec![
                    serde_json::json!({
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "old request"}]
                    }),
                    serde_json::json!({
                        "type": "compaction",
                        "encrypted_content": "opaque"
                    }),
                ],
                usage: None,
            },
        )
    }

    #[test]
    fn linear_appends_build_context() {
        let mut m = manager();
        m.append_message(AgentMessage::user("one")).unwrap();
        m.append_message(AgentMessage::user("two")).unwrap();
        let ctx = m.build_session_context();
        assert_eq!(ctx.messages.len(), 2);
    }

    #[test]
    fn usage_totals_include_saved_provider_operations() {
        let mut manager = manager();
        let mut answer = AssistantMessage::empty("openai-responses", "openai", "gpt-test");
        answer.usage = Usage {
            input: 20,
            cache_read: 80,
            cache_read_available: true,
            ..Default::default()
        };
        manager
            .append_message(AgentMessage::Assistant(answer))
            .unwrap();
        manager
            .append_compaction(
                "summary".into(),
                100,
                Vec::new(),
                Some(Usage {
                    input: 10,
                    ..Default::default()
                }),
                None,
            )
            .unwrap();

        let totals = manager.usage_totals();
        assert_eq!(totals.input, 30);
        assert_eq!(totals.cache_read, 80);
        assert!(totals.cache_read_available);
    }

    #[test]
    fn batched_messages_with_info_persist_as_one_branch() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let mut m = SessionManager::create(&cwd, Some(dir.path().join("sessions"))).unwrap();
        m.append_messages_with_session_info(
            [AgentMessage::user("one"), assistant("test", "test", "two")],
            "imported",
        )
        .unwrap();

        let reopened = SessionManager::open(m.session_file().unwrap()).unwrap();
        assert_eq!(reopened.entries().len(), 3);
        assert_eq!(reopened.branch_entries(None).len(), 3);
        assert_eq!(reopened.session_name().as_deref(), Some("imported"));
    }

    #[test]
    fn branching_moves_leaf() {
        let mut m = manager();
        let a = m.append_message(AgentMessage::user("a")).unwrap();
        let _b = m.append_message(AgentMessage::user("b")).unwrap();
        m.branch(&a).unwrap();
        let c = m.append_message(AgentMessage::user("c")).unwrap();
        let path: Vec<String> = m
            .branch_entries(None)
            .iter()
            .map(|e| e.id().to_string())
            .collect();
        assert_eq!(path, vec![a, c]);
        assert_eq!(m.children(path.first().map(String::as_str)).len(), 2);
    }

    #[test]
    fn branch_summary_can_move_to_root() {
        let mut m = manager();
        let first = m.append_message(AgentMessage::user("first")).unwrap();
        let second = m.append_message(AgentMessage::user("second")).unwrap();
        let messages = m.branch_messages_after(&second, Some(&first));
        assert!(matches!(
            messages.as_slice(),
            [AgentMessage::User(user)] if user.content.as_text() == "second"
        ));

        let summary = m
            .branch_with_summary(None, &second, "old work".into(), None, None)
            .unwrap();
        assert_eq!(m.leaf_id(), Some(summary.as_str()));
        assert_eq!(m.get_entry(&summary).unwrap().parent_id(), None);
    }

    #[test]
    fn compaction_with_retained_tail_replaces_history() {
        let mut m = manager();
        m.append_message(AgentMessage::user("old1")).unwrap();
        m.append_message(AgentMessage::user("old2")).unwrap();
        m.append_compaction(
            "summary of old".into(),
            5000,
            vec![AgentMessage::user("kept")],
            None,
            None,
        )
        .unwrap();
        m.append_message(AgentMessage::user("new")).unwrap();
        let ctx = m.build_session_context();
        let texts: Vec<String> = ctx
            .messages
            .iter()
            .map(|msg| match msg {
                AgentMessage::User(u) => u.content.as_text(),
                AgentMessage::CompactionSummary(c) => format!("summary:{}", c.summary),
                other => other.role().to_string(),
            })
            .collect();
        assert_eq!(texts, vec!["summary:summary of old", "kept", "new"]);
    }

    #[test]
    fn empty_summary_checkpoint_replays_only_verbatim_history() {
        let mut manager = manager();
        manager
            .append_message(AgentMessage::user("discarded"))
            .unwrap();
        let retained = vec![AgentMessage::user("verbatim")];
        manager
            .append_compaction(String::new(), 100, retained.clone(), None, None)
            .unwrap();

        assert_eq!(manager.build_session_context().messages, retained);
    }

    #[test]
    fn matching_openai_model_restores_remote_history_and_trailing_turns() {
        let model = openai_model();
        let mut manager = manager();
        manager.append_message(AgentMessage::user("old")).unwrap();
        manager
            .append_compaction(
                "portable summary".into(),
                2_000,
                vec![AgentMessage::user("local tail")],
                None,
                Some(remote_details(&model)),
            )
            .unwrap();
        manager
            .append_message(AgentMessage::user("after compaction"))
            .unwrap();
        manager
            .append_message(assistant("openai", "gpt-test", "continued"))
            .unwrap();

        let restored = manager.build_openai_compaction_context(&model).unwrap();
        assert_eq!(restored.replacement_history.len(), 2);
        assert_eq!(restored.replacement_history[1]["type"], "compaction");
        assert_eq!(restored.messages.len(), 2);
        assert!(matches!(
            &restored.messages[0],
            AgentMessage::User(user) if user.content.as_text() == "after compaction"
        ));
    }

    #[test]
    fn remote_history_drops_other_model_turns_but_keeps_current_prompt() {
        let model = openai_model();
        let mut manager = manager();
        manager
            .append_compaction(
                "portable summary".into(),
                2_000,
                vec![],
                None,
                Some(remote_details(&model)),
            )
            .unwrap();
        manager
            .append_message(AgentMessage::user("question for Claude"))
            .unwrap();
        manager
            .append_message(assistant("anthropic", "claude-test", "Claude answer"))
            .unwrap();
        manager
            .append_message(AgentMessage::user("back to OpenAI"))
            .unwrap();

        let restored = manager.build_openai_compaction_context(&model).unwrap();
        assert_eq!(restored.messages.len(), 1);
        assert!(matches!(
            &restored.messages[0],
            AgentMessage::User(user) if user.content.as_text() == "back to OpenAI"
        ));

        let mut other_model = model.clone();
        other_model.id = "gpt-other".into();
        assert!(
            manager
                .build_openai_compaction_context(&other_model)
                .is_none()
        );
    }

    #[test]
    fn persist_and_reopen_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut m = SessionManager::create(&cwd, Some(dir.path().join("sessions"))).unwrap();
        m.append_message(AgentMessage::user("persisted")).unwrap();
        m.append_session_info("my task").unwrap();
        let path = m.session_file().unwrap().to_path_buf();

        let reopened = SessionManager::open(&path).unwrap();
        assert_eq!(reopened.entries().len(), 2);
        assert_eq!(reopened.session_name().as_deref(), Some("my task"));
        let listings = SessionManager::list(&cwd, &dir.path().join("sessions")).unwrap();
        assert_eq!(listings.len(), 1);
        assert_eq!(listings[0].name.as_deref(), Some("my task"));
    }

    #[test]
    fn empty_session_is_lazy_and_header_only_files_are_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let sessions = dir.path().join("sessions");
        let mut manager = SessionManager::create(&cwd, Some(sessions.clone())).unwrap();
        let path = manager.session_file().unwrap().to_path_buf();
        assert!(!path.exists());

        let legacy = path.with_file_name("legacy.jsonl");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(
            &legacy,
            format!("{}\n", serde_json::to_string(manager.header()).unwrap()),
        )
        .unwrap();
        assert!(SessionManager::list(&cwd, &sessions).unwrap().is_empty());

        manager
            .append_message(AgentMessage::user("first message"))
            .unwrap();
        assert!(path.exists());
        assert_eq!(SessionManager::list(&cwd, &sessions).unwrap().len(), 1);
    }

    #[test]
    fn a_listing_shows_the_first_message_as_the_user_typed_it() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let sessions = dir.path().join("sessions");
        let mut manager = SessionManager::create(&cwd, Some(sessions.clone())).unwrap();
        // A typed skill command: the skill for the model, and what was
        // typed beside it.
        manager
            .append_message(AgentMessage::User(super_ai::UserMessage {
                content: super_ai::UserContent::Blocks(vec![super_ai::ContentBlock::text(
                    "the skill's text",
                )]),
                typed: Some("/review src".into()),
                timestamp: 1,
            }))
            .unwrap();
        manager
            .append_message(AgentMessage::system("session_lists", "the lists"))
            .unwrap();
        let listed = SessionManager::list(&cwd, &sessions).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].first_message.as_deref(), Some("/review src"));

        // The context's messages are read without copying them, the ones a
        // compaction kept included.
        let roles = |manager: &SessionManager| -> Vec<&'static str> {
            manager
                .context_messages()
                .into_iter()
                .map(AgentMessage::role)
                .collect()
        };
        assert_eq!(roles(&manager), ["user", "system"]);
        manager
            .append_compaction(
                "summary".into(),
                10,
                vec![AgentMessage::user("kept")],
                None,
                None,
            )
            .unwrap();
        manager.append_message(AgentMessage::user("next")).unwrap();
        assert_eq!(roles(&manager), ["user", "user"]);
    }

    #[test]
    fn a_persisted_header_is_found_by_id_but_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let sessions = dir.path().join("sessions");
        let mut manager = SessionManager::create(&cwd, Some(sessions.clone())).unwrap();
        let path = manager.session_file().unwrap().to_path_buf();
        manager.persist_header().unwrap();
        manager.persist_header().unwrap();
        let header = format!("{}\n", serde_json::to_string(manager.header()).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), header);

        // An empty session stays out of the listings, an explicit id finds it.
        assert!(SessionManager::list(&cwd, &sessions).unwrap().is_empty());
        let id = manager.session_id().to_string();
        assert_eq!(
            SessionManager::find_by_id(&sessions, &id[..8]).unwrap(),
            Some(path.clone())
        );
        assert_eq!(SessionManager::find_by_id(&sessions, "zzzz").unwrap(), None);
        let reopened = SessionManager::open(&path).unwrap();
        assert_eq!(reopened.session_id(), id);
        assert!(reopened.entries().is_empty());

        // The first entry follows the header; the header is not written twice.
        manager.append_message(AgentMessage::user("first")).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.starts_with(&header));
        assert_eq!(SessionManager::list(&cwd, &sessions).unwrap().len(), 1);

        // Nothing to write for an in-memory session.
        let mut in_memory = SessionManager::in_memory(&cwd);
        in_memory.persist_header().unwrap();
        assert!(!in_memory.is_persisted());
    }

    #[test]
    fn child_session_records_its_parent() {
        let parent = manager();
        let child = parent.create_child().unwrap();
        assert_eq!(
            child.header().parent_session.as_deref(),
            Some(format!("session:{}", parent.session_id()).as_str())
        );

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let parent = SessionManager::create(&cwd, Some(dir.path().join("sessions"))).unwrap();
        let parent_file = parent.session_file().unwrap().display().to_string();
        let mut child = parent.create_child().unwrap();
        assert!(!child.session_file().unwrap().exists());
        child
            .append_message(AgentMessage::user("child work"))
            .unwrap();
        let reopened = SessionManager::open(child.session_file().unwrap()).unwrap();
        assert_eq!(
            reopened.header().parent_session.as_deref(),
            Some(parent_file.as_str())
        );
    }

    #[test]
    fn child_sessions_nest_in_their_parents_folder_and_are_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let sessions = dir.path().join("sessions");
        let mut parent = SessionManager::create(&cwd, Some(sessions.clone())).unwrap();
        parent
            .append_message(AgentMessage::user("main work"))
            .unwrap();
        let parent_file = parent.session_file().unwrap().to_path_buf();

        let mut child = parent.create_child_named(Some("a1b2c3d4e"), &cwd).unwrap();
        child
            .append_message(AgentMessage::user("child work"))
            .unwrap();
        child.append_custom(SUBAGENT_ENTRY, None).unwrap();
        let child_file = child.session_file().unwrap().to_path_buf();
        assert_eq!(child_file, agents_dir(&parent_file).join("a1b2c3d4e.jsonl"));
        assert_eq!(
            child_file,
            parent_file
                .with_extension("")
                .join("agents/a1b2c3d4e.jsonl")
        );
        // A child's children nest one folder further, in a folder of their
        // own working directory if they have one.
        let elsewhere = dir.path().join("worktree");
        let mut grandchild = child
            .create_child_named(Some("a9z8y7x6w"), &elsewhere)
            .unwrap();
        grandchild
            .append_message(AgentMessage::user("deeper"))
            .unwrap();
        assert_eq!(
            grandchild.session_file().unwrap(),
            child_file.with_extension("").join("agents/a9z8y7x6w.jsonl")
        );
        assert_eq!(grandchild.cwd(), elsewhere);
        assert_eq!(grandchild.header().cwd, elsewhere.display().to_string());
        // A child named by nobody is stored under its own id.
        let mut unnamed = parent.create_child().unwrap();
        unnamed
            .append_message(AgentMessage::user("workflow work"))
            .unwrap();
        assert_eq!(
            unnamed.session_file().unwrap(),
            agents_dir(&parent_file).join(format!("{}.jsonl", unnamed.session_id()))
        );
        // A child stored next to the sessions, as before the folders.
        let mut flat = SessionManager::create(&cwd, Some(sessions.clone())).unwrap();
        flat.append_message(AgentMessage::user("old child"))
            .unwrap();
        flat.append_custom(SUBAGENT_ENTRY, Some(serde_json::json!({"taskName": "x"})))
            .unwrap();
        assert_eq!(flat.session_file().unwrap().parent(), parent_file.parent());

        let listed = SessionManager::list(&cwd, &sessions).unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].id, parent.session_id());
        let everywhere = SessionManager::list_all(&sessions).unwrap();
        assert_eq!(everywhere.len(), 1, "{everywhere:?}");
        assert_eq!(everywhere[0].id, parent.session_id());
        // Nor is a nested child found by its id.
        assert_eq!(
            SessionManager::find_by_id(&sessions, child.session_id()).unwrap(),
            None
        );
        let mut children = parent.stored_children();
        children.sort();
        let mut expected = vec![
            child_file.clone(),
            unnamed.session_file().unwrap().to_path_buf(),
        ];
        expected.sort();
        assert_eq!(children, expected);
        assert_eq!(
            child.stored_children(),
            [grandchild.session_file().unwrap()]
        );
        // Its file is an agent's, which a user does not open or fork as a
        // session of its own; the parent's is not.
        assert!(SessionManager::is_agent_session(&child_file));
        assert!(!SessionManager::is_agent_session(&parent_file));
        let refused = SessionManager::refuse_agent_session(&child_file)
            .unwrap_err()
            .to_string();
        assert_eq!(
            refused,
            format!(
                "{} is the session of an agent, not a session of its own; open the session that started it.",
                child_file.display()
            )
        );
        assert!(SessionManager::refuse_agent_session(&parent_file).is_ok());
        // A reopened child is the same session in the same place.
        let reopened = SessionManager::open(&child_file).unwrap();
        assert_eq!(reopened.session_id(), child.session_id());
        assert_eq!(reopened.stored_children().len(), 1);
        // An in-memory session has no stored children, and its children are
        // in memory.
        let memory = SessionManager::in_memory(&cwd);
        assert!(memory.stored_children().is_empty());
        assert!(
            !memory
                .create_child_named(Some("a1"), &cwd)
                .unwrap()
                .is_persisted()
        );
        assert!(parent.create_child_named(Some("../up"), &cwd).is_err());
    }

    #[test]
    fn model_and_thinking_tracked() {
        let mut m = manager();
        m.append_model_change("anthropic", "claude-sonnet-4-5")
            .unwrap();
        m.append_thinking_level_change(ThinkingLevel::High).unwrap();
        let ctx = m.build_session_context();
        assert_eq!(
            ctx.model,
            Some(("anthropic".into(), "claude-sonnet-4-5".into()))
        );
        assert_eq!(ctx.thinking_level, Some(ThinkingLevel::High));
        assert!(ctx.messages.is_empty());
    }

    #[test]
    fn active_branch_fork_excludes_selected_user_message_for_editing() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut source = SessionManager::create(&cwd, Some(dir.path().join("sessions"))).unwrap();
        let first = source.append_message(AgentMessage::user("first")).unwrap();
        let selected = source
            .append_message(AgentMessage::user("selected"))
            .unwrap();
        source
            .append_message(AgentMessage::user("abandoned"))
            .unwrap();

        let fork = source.fork_active_branch(Some(&selected), false).unwrap();
        assert_eq!(fork.leaf_id(), Some(first.as_str()));
        assert_eq!(fork.entries().len(), 1);
        assert_ne!(fork.session_id(), source.session_id());
        assert_eq!(
            fork.header().parent_session.as_deref(),
            source
                .session_file()
                .map(|path| path.to_string_lossy())
                .as_deref()
        );
    }

    #[test]
    fn jsonl_serialization_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("session.jsonl");
        let mut source = manager();
        source
            .append_message(AgentMessage::user("portable"))
            .unwrap();
        std::fs::write(&target, source.to_jsonl().unwrap()).unwrap();
        let reopened = SessionManager::open(&target).unwrap();
        assert_eq!(reopened.entries().len(), 1);
    }

    #[test]
    fn in_memory_session_restores_external_entries() {
        let mut original = SessionManager::in_memory(Path::new("/work"));
        original
            .append_message(AgentMessage::user("restored"))
            .unwrap();
        let restored =
            SessionManager::in_memory_with_entries(Path::new("/work"), original.entries().to_vec());
        assert_eq!(
            restored.build_session_context().messages,
            original.build_session_context().messages
        );
        assert_eq!(restored.leaf_id(), original.leaf_id());
        assert!(!restored.is_persisted());
    }

    #[test]
    fn open_repairs_missing_final_newline_before_append() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut source = SessionManager::create(&cwd, Some(dir.path().join("sessions"))).unwrap();
        source
            .append_message(AgentMessage::user("before repair"))
            .unwrap();
        let path = source.session_file().unwrap().to_path_buf();
        drop(source);

        let mut text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.pop(), Some('\n'));
        std::fs::write(&path, text).unwrap();

        let mut reopened = SessionManager::open(&path).unwrap();
        reopened
            .append_message(AgentMessage::user("after repair"))
            .unwrap();
        drop(reopened);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n'));
        assert_eq!(text.lines().count(), 3);
        for line in text.lines() {
            let _: Value = serde_json::from_str(line).unwrap();
        }
        assert_eq!(SessionManager::open(&path).unwrap().entries().len(), 2);
    }

    #[test]
    fn sibling_of_in_memory_session_stays_in_memory() {
        let source = manager();
        let sibling = source.create_sibling().unwrap();
        assert!(!sibling.is_persisted());
    }

    #[test]
    #[ignore = "release-mode performance benchmark"]
    fn benchmark_performance_session_append() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let session_dir = dir.path().join("sessions");
        super_bench::measure(
            "session_append_500",
            11,
            1,
            "500_persisted_user_messages",
            || {
                let mut manager = SessionManager::create(&cwd, Some(session_dir.clone())).unwrap();
                for index in 0..500 {
                    manager
                        .append_message(AgentMessage::user(format!(
                            "message {index}: deterministic session append benchmark"
                        )))
                        .unwrap();
                }
                manager.entries().len()
            },
        );
    }
}
