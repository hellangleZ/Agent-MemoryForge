use once_cell::sync::Lazy;
use parking_lot::{Mutex, RwLock};
use regex::Regex;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

pub fn hex_sha256(data: &[u8]) -> String {
    let h = Sha256::digest(data);
    h.iter().map(|b| format!("{b:02x}")).collect()
}

static ENTRY_PREFIX: &str = "<!-- am:entry ";
static ENTRY_SUFFIX: &str = " -->";

#[derive(Debug, Clone)]
pub struct ParsedEntry {
    pub metadata: Map<String, Value>,
    pub content: String,
    pub start_line: i64,
}

pub fn format_entry(metadata: &Map<String, Value>, content_md: &str) -> String {
    let meta_str = serde_json::to_string(metadata).unwrap_or_else(|_| "{}".into());
    let body = content_md.trim_end();
    if body.is_empty() {
        format!("{ENTRY_PREFIX}{meta_str}{ENTRY_SUFFIX}\n")
    } else {
        format!("{ENTRY_PREFIX}{meta_str}{ENTRY_SUFFIX}\n{body}\n")
    }
}

fn parse_header(line: &str) -> Option<Map<String, Value>> {
    let s = line.trim();
    if s.starts_with(ENTRY_PREFIX) && s.ends_with(ENTRY_SUFFIX) {
        let raw = &s[ENTRY_PREFIX.len()..s.len() - ENTRY_SUFFIX.len()];
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(m)) => Some(m),
            _ => None,
        }
    } else {
        None
    }
}

pub fn iter_entries(text: &str) -> Vec<ParsedEntry> {
    let mut out = Vec::new();
    let mut cur_meta: Option<Map<String, Value>> = None;
    let mut cur_start = 1i64;
    let mut body: Vec<&str> = Vec::new();
    let emit = |out: &mut Vec<ParsedEntry>,
                m: Option<Map<String, Value>>,
                start: i64,
                b: &mut Vec<&str>| {
        if let Some(meta) = m {
            out.push(ParsedEntry {
                metadata: meta,
                content: b.join("\n").trim().to_string(),
                start_line: start,
            });
        }
    };
    for (idx, line) in text.lines().enumerate() {
        if let Some(meta) = parse_header(line) {
            emit(&mut out, cur_meta.take(), cur_start, &mut body);
            body.clear();
            cur_meta = Some(meta);
            cur_start = (idx + 1) as i64;
        } else if cur_meta.is_some() {
            body.push(line);
        }
    }
    emit(&mut out, cur_meta, cur_start, &mut body);
    out
}

pub fn first_json_code_block(text: &str) -> Option<Map<String, Value>> {
    let mut inside = false;
    let mut buf = Vec::new();
    for line in text.lines() {
        let s = line.trim();
        if !inside {
            if let Some(rest) = s.strip_prefix("```") {
                if rest.trim().eq_ignore_ascii_case("json") {
                    inside = true;
                }
            }
            continue;
        }
        if s == "```" {
            return match serde_json::from_str::<Value>(&buf.join("\n")) {
                Ok(Value::Object(m)) => Some(m),
                _ => None,
            };
        }
        buf.push(line);
    }
    None
}

static METADATA_KEY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#""(?:created_at|entry_id|memory_kind|source|tenant_id|workspace_id|tags)"\s*:"#)
        .unwrap()
});
static WS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s+").unwrap());
static COMMENT_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)<!--\s*am:entry\b.*?-->").unwrap());

pub fn clean_context_text(value: &str) -> String {
    let mut text = COMMENT_RE.replace_all(value, "").to_string();
    if let Some((_, tail)) = text.rsplit_once("-->") {
        text = tail.to_string();
    }
    if !text.contains("-[") {
        text = text.replace(['[', ']'], "");
    }
    text = WS_RE.replace_all(&text, " ").trim().to_string();
    if METADATA_KEY_RE.is_match(&text) {
        return String::new();
    }
    text.trim_matches(|c: char| c.is_whitespace() || c == '…')
        .to_string()
}

pub fn clean_index_snippet(content: &str, metadata: &Map<String, Value>) -> String {
    let subject = metadata
        .get("subject")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let relation = metadata
        .get("relation")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let obj = metadata
        .get("obj")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !subject.is_empty() && !relation.is_empty() && !obj.is_empty() {
        return format!("{subject} -[{relation}]-> {obj}");
    }
    let cleaned = clean_context_text(content);
    if cleaned.len() > 240 {
        cleaned.chars().take(240).collect::<String>() + "…"
    } else {
        cleaned
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tokenized {
    pub terms: Vec<String>,
}

/// CJK unigram + bigram tokens and ASCII word tokens for FTS5 / BM25.
pub fn tokenize_cjk_and_words(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut ascii = String::new();
    let mut cjk_run: Vec<char> = Vec::new();
    let flush_ascii = |s: &mut String, out: &mut Vec<String>| {
        if !s.is_empty() {
            if !s.is_empty() {
                out.push(s.to_lowercase());
            }
            s.clear();
        }
    };
    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        for ch in run.iter() {
            out.push(ch.to_string());
        }
        for w in run.windows(2) {
            out.push(format!("{}{}", w[0], w[1]));
        }
        run.clear();
    };
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-' {
            ascii.push(ch);
        } else {
            flush_ascii(&mut ascii, &mut terms);
            if is_cjk(ch) {
                cjk_run.push(ch);
            } else {
                flush_cjk(&mut cjk_run, &mut terms);
            }
        }
    }
    flush_ascii(&mut ascii, &mut terms);
    flush_cjk(&mut cjk_run, &mut terms);
    terms
}

fn is_cjk(ch: char) -> bool {
    let u = ch as u32;
    (0x4E00..=0x9FFF).contains(&u)
        || (0x3400..=0x4DBF).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
}

pub fn trigrams(text: &str) -> HashSet<u64> {
    let lower = text.to_lowercase();
    let chars: Vec<char> = lower.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = HashSet::new();
    if chars.len() < 3 {
        out.insert(hash_trigram(&chars.iter().collect::<String>()));
        return out;
    }
    for w in chars.windows(3) {
        out.insert(hash_trigram(&w.iter().collect::<String>()));
    }
    out
}

fn hash_trigram(s: &str) -> u64 {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    let d = h.finalize();
    u64::from_le_bytes(d[..8].try_into().unwrap())
}

#[derive(Debug, Clone)]
pub struct DocInput {
    pub doc_key: String,
    pub path: String,
    pub line: i64,
    pub entry_id: Option<String>,
    pub tier: Option<String>,
    pub scope: Option<String>,
    pub memory_kind: Option<String>,
    pub created_at: Option<String>,
    pub content: String,
    pub metadata: Map<String, Value>,
    pub vector: Option<Vec<f32>>,
}

struct StoredDoc {
    input: DocInput,
    lower_content: String,
    terms: HashMap<String, f64>,
    doc_len: f64,
    snippet: String,
    trigrams: HashSet<u64>,
}

#[derive(Default)]
pub struct SearchFilters<'a> {
    pub tiers: Option<&'a [String]>,
    pub scopes: Option<&'a [String]>,
    pub memory_kinds: Option<&'a [String]>,
    pub path_prefixes: Option<&'a [String]>,
    pub viewer_user_id: Option<Option<&'a str>>,
}

pub const PRIVATE_TIERS: [&str; 3] = ["stm", "wm", "preferences"];

pub fn tier_visible(
    tier: &str,
    metadata: &Map<String, Value>,
    viewer: Option<Option<&str>>,
) -> bool {
    let Some(viewer) = viewer else {
        return true;
    };
    if !PRIVATE_TIERS.contains(&tier) {
        return true;
    }
    let Some(owner) = viewer else {
        return false;
    };
    if owner.is_empty() {
        return false;
    }
    metadata.get("user_id").and_then(|v| v.as_str()) == Some(owner)
}

struct Inner {
    docs: HashMap<String, StoredDoc>,
    by_path: HashMap<String, HashSet<String>>,
    postings: HashMap<String, HashMap<String, f64>>,
    tri_postings: HashMap<u64, HashSet<String>>,
    total_len: f64,
}

pub struct WorkspaceIndex {
    root: PathBuf,
    sqlite_path: PathBuf,
    sqlite: Mutex<Option<Connection>>,
    inner: RwLock<Inner>,
}

#[derive(Debug, Clone)]
pub struct LocalHit {
    pub score: f64,
    pub snippet: String,
    pub path: String,
    pub line: i64,
    pub entry_id: Option<String>,
    pub tier: Option<String>,
    pub scope: Option<String>,
    pub created_at: Option<String>,
    pub metadata: Map<String, Value>,
}

impl LocalHit {
    fn from_doc(d: &StoredDoc, score: f64) -> Self {
        Self {
            score,
            snippet: d.snippet.clone(),
            path: d.input.path.clone(),
            line: d.input.line,
            entry_id: d.input.entry_id.clone(),
            tier: d.input.tier.clone(),
            scope: d.input.scope.clone(),
            created_at: d.input.created_at.clone(),
            metadata: d.input.metadata.clone(),
        }
    }
    pub fn to_hit_value(&self) -> Value {
        serde_json::json!({
            "score": self.score,
            "snippet": self.snippet,
            "path": self.path,
            "line": self.line,
            "entry_id": self.entry_id,
            "tier": self.tier,
            "scope": self.scope,
            "memory_kind": self.metadata.get("memory_kind").cloned().unwrap_or(Value::Null),
            "created_at": self.created_at,
            "metadata": self.metadata,
        })
    }
}

impl WorkspaceIndex {
    pub fn open(ws_root: &Path) -> Result<Self, String> {
        let idx_dir = ws_root.join(".index");
        std::fs::create_dir_all(&idx_dir).map_err(|e| e.to_string())?;
        let sqlite_path = idx_dir.join("index.sqlite");
        let idx = Self {
            root: ws_root.to_path_buf(),
            sqlite_path,
            sqlite: Mutex::new(None),
            inner: RwLock::new(Inner {
                docs: HashMap::new(),
                by_path: HashMap::new(),
                postings: HashMap::new(),
                tri_postings: HashMap::new(),
                total_len: 0.0,
            }),
        };
        idx.init_sqlite()?;
        idx.load_from_disk()?;
        Ok(idx)
    }

    fn init_sqlite(&self) -> Result<(), String> {
        let conn = Connection::open(&self.sqlite_path).map_err(|e| e.to_string())?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA temp_store=MEMORY;
             CREATE TABLE IF NOT EXISTS docs (
               doc_key TEXT PRIMARY KEY,
               path TEXT NOT NULL,
               entry_id TEXT,
               tier TEXT,
               scope TEXT,
               memory_kind TEXT,
               created_at TEXT,
               line_start INTEGER NOT NULL,
               content TEXT NOT NULL,
               tokens TEXT NOT NULL,
               metadata_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_docs_path ON docs(path);
             CREATE INDEX IF NOT EXISTS idx_docs_tier ON docs(tier);
             CREATE VIRTUAL TABLE IF NOT EXISTS docs_fts USING fts5(tokens, content='docs', content_rowid='rowid', tokenize='unicode61');
             CREATE TRIGGER IF NOT EXISTS docs_ai AFTER INSERT ON docs BEGIN
               INSERT INTO docs_fts(rowid, tokens) VALUES (new.rowid, new.tokens);
             END;
             CREATE TRIGGER IF NOT EXISTS docs_ad AFTER DELETE ON docs BEGIN
               INSERT INTO docs_fts(docs_fts, rowid, tokens) VALUES('delete', old.rowid, old.tokens);
             END;",
        ).map_err(|e| e.to_string())?;
        *self.sqlite.lock() = Some(conn);
        Ok(())
    }

    fn load_from_disk(&self) -> Result<(), String> {
        let guard = self.sqlite.lock();
        let Some(conn) = guard.as_ref() else {
            return Ok(());
        };
        let mut stmt = conn.prepare("SELECT doc_key, path, entry_id, tier, scope, memory_kind, created_at, line_start, content, metadata_json FROM docs")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                let meta_s: String = r.get(9)?;
                let meta: Map<String, Value> = serde_json::from_str(&meta_s).unwrap_or_default();
                Ok(DocInput {
                    doc_key: r.get(0)?,
                    path: r.get(1)?,
                    entry_id: r.get(2)?,
                    tier: r.get(3)?,
                    scope: r.get(4)?,
                    memory_kind: r.get(5)?,
                    created_at: r.get(6)?,
                    line: r.get(7)?,
                    content: r.get(8)?,
                    metadata: meta,
                    vector: None,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut inner = self.inner.write();
        for row in rows.flatten() {
            insert_inner(&mut inner, row);
        }
        Ok(())
    }

    pub fn upsert_docs(&self, inputs: &[DocInput]) -> Result<(), String> {
        {
            let mut inner = self.inner.write();
            for input in inputs {
                insert_inner(&mut inner, input.clone());
            }
        }
        let guard = self.sqlite.lock();
        if let Some(conn) = guard.as_ref() {
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            for input in inputs {
                self.upsert_sqlite(&tx, input)?;
            }
            tx.commit().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn upsert_sqlite(&self, conn: &Connection, input: &DocInput) -> Result<(), String> {
        let tokens: Vec<String> = input
            .content
            .split_whitespace()
            .flat_map(tokenize_cjk_and_words)
            .collect();
        let token_str = dedup_preserve(tokens).join(" ");
        conn.execute(
            "DELETE FROM docs WHERE doc_key = ?1",
            params![input.doc_key],
        )
        .map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO docs (doc_key, path, entry_id, tier, scope, memory_kind, created_at, line_start, content, tokens, metadata_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![input.doc_key, input.path, input.entry_id, input.tier, input.scope, input.memory_kind, input.created_at, input.line, input.content, token_str, Value::Object(input.metadata.clone()).to_string()],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn remove_by_path(&self, path: &str) -> Result<usize, String> {
        let removed = {
            let mut inner = self.inner.write();
            remove_path_inner(&mut inner, path)
        };
        let guard = self.sqlite.lock();
        if let Some(conn) = guard.as_ref() {
            conn.execute("DELETE FROM docs WHERE path = ?1", params![path])
                .map_err(|e| e.to_string())?;
        }
        Ok(removed)
    }

    pub fn delete_doc_key(&self, doc_key: &str) -> Result<bool, String> {
        let removed = {
            let mut inner = self.inner.write();
            remove_doc(&mut inner, doc_key).is_some()
        };
        let guard = self.sqlite.lock();
        if let Some(conn) = guard.as_ref() {
            conn.execute("DELETE FROM docs WHERE doc_key = ?1", params![doc_key])
                .map_err(|e| e.to_string())?;
        }
        Ok(removed)
    }

    pub fn rebuild_from_files(&self, ws_root: &Path) -> Result<usize, String> {
        self.remove_all()?;
        let files = list_md_files(ws_root);
        let mut count = 0;
        let mut batch = Vec::new();
        for path in files {
            let rel = path
                .strip_prefix(ws_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            for entry in iter_entries(&text) {
                let content = entry.content;
                if content.is_empty() {
                    continue;
                }
                let meta = entry.metadata;
                let key = meta
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("{rel}:{}", entry.start_line));
                let tier = meta
                    .get("tier")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                batch.push(DocInput {
                    doc_key: key,
                    path: rel.clone(),
                    line: entry.start_line,
                    entry_id: meta
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    tier,
                    scope: meta
                        .get("scope")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    memory_kind: meta
                        .get("memory_kind")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    created_at: meta
                        .get("created_at")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    content,
                    metadata: meta,
                    vector: None,
                });
                count += 1;
            }
        }
        // Chunk large batches to bound memory per transaction
        for chunk in batch.chunks(500) {
            self.upsert_docs(chunk)?;
        }
        Ok(count)
    }

    pub fn remove_all(&self) -> Result<(), String> {
        {
            let mut inner = self.inner.write();
            inner.docs.clear();
            inner.by_path.clear();
            inner.postings.clear();
            inner.tri_postings.clear();
            inner.total_len = 0.0;
        }
        let guard = self.sqlite.lock();
        if let Some(conn) = guard.as_ref() {
            conn.execute("DELETE FROM docs", [])
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn apply_batch(
        &self,
        deletes_paths: &[String],
        upserts: &[DocInput],
    ) -> Result<(), String> {
        let guard = self.sqlite.lock();
        if let Some(conn) = guard.as_ref() {
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            for p in deletes_paths {
                tx.execute("DELETE FROM docs WHERE path = ?1", params![p])
                    .map_err(|e| e.to_string())?;
            }
            for input in upserts {
                self.upsert_sqlite(&tx, input)?;
            }
            tx.commit().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn apply_memory_batch(&self, deletes_paths: &[String], upserts: &[DocInput]) {
        let mut inner = self.inner.write();
        for p in deletes_paths {
            remove_path_inner(&mut inner, p);
        }
        for input in upserts {
            insert_inner(&mut inner, input.clone());
        }
    }

    pub fn mtime_path(&self) -> &Path {
        &self.sqlite_path
    }

    pub fn indexed_count(&self) -> usize {
        self.inner.read().docs.len()
    }

    /// Look up the workspace-relative path for an indexed entry id.
    pub fn path_for_entry_id(&self, entry_id: &str) -> Option<String> {
        let inner = self.inner.read();
        inner
            .docs
            .values()
            .find(|d| d.input.entry_id.as_deref() == Some(entry_id))
            .map(|d| d.input.path.clone())
    }

    /// Count rows directly from SQLite FTS5 to cross-check parity in tests.
    pub fn fts5_match_count(&self, query: &str) -> usize {
        let tokens: Vec<String> = tokenize_cjk_and_words(query)
            .into_iter()
            .filter(|t| t.chars().count() > 1 || t.is_ascii())
            .collect();
        if tokens.is_empty() {
            return 0;
        }
        let q: String = dedup_preserve(tokens)
            .into_iter()
            .map(|t| format!("\"{}\"", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" OR ");
        let guard = self.sqlite.lock();
        if let Some(conn) = guard.as_ref() {
            return conn
                .query_row(
                    "SELECT count(*) FROM docs_fts WHERE docs_fts MATCH ?1",
                    params![q],
                    |r| r.get(0),
                )
                .unwrap_or(0);
        }
        0
    }

    pub fn search(
        &self,
        query: &str,
        top_k: usize,
        filters: &SearchFilters<'_>,
        vector: Option<&[f32]>,
    ) -> Vec<LocalHit> {
        if top_k == 0 {
            return Vec::new();
        }
        let inner = self.inner.read();
        let n_docs = inner.docs.len() as f64;
        if n_docs == 0.0 {
            return Vec::new();
        }
        let raw_q_terms = tokenize_cjk_and_words(query);
        let has_bigram = raw_q_terms
            .iter()
            .any(|t| !t.is_ascii() && t.chars().count() == 2);
        let q_terms = dedup_preserve(if has_bigram {
            raw_q_terms
                .into_iter()
                .filter(|t| t.is_ascii() || t.chars().count() != 1)
                .collect()
        } else {
            raw_q_terms
        });
        if q_terms.is_empty() {
            return Vec::new();
        }
        let avgdl = if inner.total_len > 0.0 {
            inner.total_len / n_docs
        } else {
            1.0
        };
        let (k1, b) = (1.2, 0.75);

        // Candidate set via postings union + trigram overlap
        let mut candidate_scores: HashMap<String, f64> = HashMap::new();
        for qt in &q_terms {
            if let Some(post) = inner.postings.get(qt) {
                let df = post.len() as f64;
                let idf = ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln();
                let weight = if qt.chars().count() == 1 && !qt.is_ascii() {
                    0.35
                } else {
                    1.0
                };
                for (doc_key, &tf) in post {
                    let doc = &inner.docs[doc_key];
                    let denom = tf + k1 * (1.0 - b + b * doc.doc_len / avgdl);
                    *candidate_scores.entry(doc_key.clone()).or_insert(0.0) +=
                        idf * (tf * (k1 + 1.0) / denom) * weight;
                }
            }
        }

        let mut scored: Vec<(String, f64)> = Vec::new();
        let q_lower = query.trim().to_lowercase();
        for (doc_key, base) in candidate_scores {
            let doc = &inner.docs[&doc_key];
            if !doc_matches(doc, filters) {
                continue;
            }
            let mut score = base;
            if !q_lower.is_empty() && doc.lower_content.contains(&q_lower) {
                score += 3.0;
            }
            if let Some(qv) = vector {
                if let Some(dv) = &doc.input.vector {
                    if dv.len() == qv.len() {
                        score += 2.0 * cosine_norm(qv, dv) as f64;
                    }
                }
            }
            scored.push((doc_key, score));
        }

        // Vector-only fallback when text overlap is empty (optional semantic layer)
        if scored.is_empty() {
            if let Some(qv) = vector {
                let mut vscored: Vec<(String, f64)> = inner
                    .docs
                    .values()
                    .filter(|d| doc_matches(d, filters))
                    .filter_map(|d| {
                        d.input
                            .vector
                            .as_ref()
                            .map(|dv| (d.input.doc_key.clone(), cosine_norm(qv, dv) as f64))
                    })
                    .filter(|(_, s)| *s > 0.25)
                    .collect();
                vscored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                vscored.truncate(top_k);
                return vscored
                    .iter()
                    .map(|(k, s)| LocalHit::from_doc(&inner.docs[k], *s))
                    .collect();
            }
            return Vec::new();
        }

        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        // One hit per (path, entry_id) is already guaranteed by doc_key; dedupe identical content per path
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (key, score) in scored {
            let doc = &inner.docs[&key];
            let dedup_key = format!("{}\u{0}{}", doc.input.path, doc.snippet);
            if !seen.insert(dedup_key) {
                continue;
            }
            out.push(LocalHit::from_doc(doc, score));
            if out.len() >= top_k {
                break;
            }
        }
        let _ = inner.tri_postings.len();
        let _ = self.root.as_os_str();
        out
    }
}

fn cosine_norm(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

fn doc_matches(doc: &StoredDoc, filters: &SearchFilters<'_>) -> bool {
    let tier = doc.input.tier.as_deref().unwrap_or("");
    if let Some(allowed) = filters.tiers {
        if !tier.is_empty() && !allowed.iter().any(|t| t == tier) {
            return false;
        }
        if tier.is_empty() {
            return false;
        }
    }
    if let Some(allowed) = filters.scopes {
        if !doc
            .input
            .scope
            .as_deref()
            .map(|s| allowed.iter().any(|x| x == s))
            .unwrap_or(false)
        {
            return false;
        }
    }
    if let Some(allowed) = filters.memory_kinds {
        if !doc
            .input
            .memory_kind
            .as_deref()
            .map(|s| allowed.iter().any(|x| x == s))
            .unwrap_or(false)
        {
            return false;
        }
    }
    if let Some(prefixes) = filters.path_prefixes {
        let p = doc.input.path.as_str();
        if !prefixes
            .iter()
            .any(|pre| p.starts_with(pre.as_str()) || p.starts_with(&format!("{pre}/")))
        {
            return false;
        }
    }
    tier_visible(tier, &doc.input.metadata, filters.viewer_user_id)
}

fn insert_inner(inner: &mut Inner, input: DocInput) {
    remove_doc(inner, &input.doc_key);
    let terms_vec = tokenize_cjk_and_words(&input.content);
    let mut tf: HashMap<String, f64> = HashMap::new();
    for t in &terms_vec {
        *tf.entry(t.clone()).or_insert(0.0) += 1.0;
    }
    let doc_len = terms_vec.len().max(1) as f64;
    let snippet = clean_index_snippet(&input.content, &input.metadata);
    let key = input.doc_key.clone();
    let path = input.path.clone();
    let tris = trigrams(&input.content);
    for (term, count) in &tf {
        inner
            .postings
            .entry(term.clone())
            .or_default()
            .insert(key.clone(), *count);
    }
    for h in &tris {
        inner
            .tri_postings
            .entry(*h)
            .or_default()
            .insert(key.clone());
    }
    inner.total_len += doc_len;
    inner.by_path.entry(path).or_default().insert(key.clone());
    let lower_content = input.content.to_lowercase();
    inner.docs.insert(
        key,
        StoredDoc {
            input,
            lower_content,
            terms: tf,
            doc_len,
            snippet,
            trigrams: tris,
        },
    );
}

fn remove_doc(inner: &mut Inner, doc_key: &str) -> Option<StoredDoc> {
    let doc = inner.docs.remove(doc_key)?;
    if let Some(s) = inner.by_path.get_mut(&doc.input.path) {
        s.remove(doc_key);
        if s.is_empty() {
            inner.by_path.remove(&doc.input.path);
        }
    }
    for term in doc.terms.keys() {
        if let Some(post) = inner.postings.get_mut(term) {
            post.remove(doc_key);
            if post.is_empty() {
                inner.postings.remove(term);
            }
        }
    }
    for h in &doc.trigrams {
        if let Some(s) = inner.tri_postings.get_mut(h) {
            s.remove(doc_key);
            if s.is_empty() {
                inner.tri_postings.remove(h);
            }
        }
    }
    inner.total_len = (inner.total_len - doc.doc_len).max(0.0);
    Some(doc)
}

fn remove_path_inner(inner: &mut Inner, path: &str) -> usize {
    let keys: Vec<String> = inner
        .by_path
        .get(path)
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    let n = keys.len();
    for k in keys {
        remove_doc(inner, &k);
    }
    n
}

fn dedup_preserve(v: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    v.into_iter().filter(|s| seen.insert(s.clone())).collect()
}

pub fn list_md_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().map(|e| e == "md").unwrap_or(false) {
                out.push(p);
            }
        }
    }
    walk(root, &mut out);
    out.sort();
    out
}

pub type SharedIndex = Arc<WorkspaceIndex>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn entry_format_roundtrip_preserves_metadata_and_lines() {
        let mut m = Map::new();
        m.insert("id".into(), json!("e1"));
        m.insert("tier".into(), json!("semantic"));
        m.insert("user_id".into(), json!("alice"));
        let text = format!(
            "{}{}",
            format_entry(&m, "line one\nline two"),
            format_entry(&m, "second")
        );
        let parsed = iter_entries(&text);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].start_line, 1);
        assert_eq!(parsed[1].start_line, 4);
        assert_eq!(parsed[0].content, "line one\nline two");
        assert_eq!(parsed[1].content, "second");
        assert_eq!(parsed[1].metadata["user_id"], "alice");
    }

    #[test]
    fn cjk_tokenization_produces_bigrams_and_unigrams() {
        let toks = tokenize_cjk_and_words("财务报销 finance_mrr");
        assert!(toks.contains(&"财务".to_string()));
        assert!(toks.contains(&"报销".to_string()));
        assert!(toks.contains(&"财".to_string()));
        assert!(toks.contains(&"finance_mrr".to_string()));
    }

    #[test]
    fn in_memory_index_bm25_trims_and_cjk_and_vector_search() {
        let dir = tempfile::tempdir().unwrap();
        let idx = WorkspaceIndex::open(dir.path()).unwrap();
        let mut meta = Map::new();
        meta.insert("user_id".into(), json!("alice"));
        idx.upsert_docs(&[
            DocInput {
                doc_key: "a".into(),
                path: "memory/a.md".into(),
                line: 1,
                entry_id: Some("a".into()),
                tier: Some("semantic".into()),
                scope: Some("project".into()),
                memory_kind: Some("semantic_fact".into()),
                created_at: None,
                content: "Rust 服务性能优化和延迟降低".into(),
                metadata: Map::new(),
                vector: Some(vec![1.0, 0.0]),
            },
            DocInput {
                doc_key: "b".into(),
                path: "stm/b.md".into(),
                line: 1,
                entry_id: Some("b".into()),
                tier: Some("stm".into()),
                scope: Some("user".into()),
                memory_kind: None,
                created_at: None,
                content: "私有笔记：Alice 的报销单".into(),
                metadata: meta,
                vector: Some(vec![0.0, 1.0]),
            },
        ])
        .unwrap();

        // Anonymous non-privileged user cannot see private STM doc
        let hits = idx.search(
            "报销",
            5,
            &SearchFilters {
                viewer_user_id: Some(None),
                ..Default::default()
            },
            None,
        );
        assert!(
            hits.is_empty(),
            "private doc must be filtered before ranking"
        );

        // Owner sees private STM doc
        let owner_hits = idx.search(
            "报销",
            5,
            &SearchFilters {
                viewer_user_id: Some(Some("alice")),
                ..Default::default()
            },
            None,
        );
        assert_eq!(owner_hits.len(), 1);

        // Vector-only query finds doc b for its owner
        let vec_hits = idx.search(
            "不存在的关键词xyz",
            5,
            &SearchFilters {
                viewer_user_id: Some(Some("alice")),
                ..Default::default()
            },
            Some(&[0.0, 1.0]),
        );
        assert_eq!(vec_hits[0].entry_id.as_deref(), Some("b"));
        assert!(idx.fts5_match_count("Rust") >= 1);
    }
}
