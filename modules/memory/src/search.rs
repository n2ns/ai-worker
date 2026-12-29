//! Pluggable retrieval layer for long-term memory.
//!
//! The default implementation uses SQLite FTS5 `trigram` (with `LIKE` fallback for 2-character
//! terms) so Chinese and English queries work locally. Later this trait can be backed by
//! semantic/vector retrieval without changing anything else.

use nexus_core::{Error, Note};
use rusqlite::{Connection, params};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

/// Retrieval boundary for long-term memory. Can be replaced independently of [`crate::notes::Notes`].
pub trait Retriever: Send + Sync {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<Note>, Error>;
    fn index(&self, note: &Note) -> Result<(), Error>;
    fn remove(&self, note: &Note) -> Result<(), Error>;
    /// All notes have been replaced.
    fn rebuild(&self) -> Result<(), Error>;
}

/// SQLite FTS5 (`trigram`) retriever with `LIKE` fallback for short 2-character keywords.
#[derive(Clone)]
pub struct FtsRetriever {
    conn: Arc<Mutex<Connection>>,
    /// Set if an incremental FTS5 write fails so the next search rebuilds the index.
    dirty: Arc<AtomicBool>,
}

impl FtsRetriever {
    pub fn new(conn: Arc<Mutex<Connection>>) -> Self {
        Self {
            conn,
            dirty: Arc::new(AtomicBool::new(false)),
        }
    }

    fn rebuild_if_dirty(&self) -> Result<(), Error> {
        if !self.dirty.load(Ordering::Acquire) {
            return Ok(());
        }
        let conn = self.conn.lock().map_err(|_| "memory lock poisoned")?;
        conn.execute("INSERT INTO notes_fts(notes_fts) VALUES('rebuild')", [])?;
        self.dirty.store(false, Ordering::Release);
        Ok(())
    }
}

impl Retriever for FtsRetriever {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<Note>, Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let terms = extract_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        self.rebuild_if_dirty()?;
        let conn = self.conn.lock().map_err(|_| "memory lock poisoned")?;
        let mut results = Vec::new();
        let mut seen = std::collections::HashSet::new();

        // 1. Trigram FTS5 match for terms with >= 3 Unicode scalar values.
        let long_terms: Vec<&str> = terms
            .iter()
            .map(String::as_str)
            .filter(|t| t.chars().count() >= 3)
            .collect();
        if !long_terms.is_empty() {
            let match_expr = long_terms
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" OR ");
            let mut stmt = conn.prepare_cached(
                "SELECT n.id, n.time, n.text
                 FROM notes_fts f
                 JOIN notes n ON n.id = f.rowid
                 WHERE notes_fts MATCH ?1
                 ORDER BY bm25(notes_fts), n.time DESC
                 LIMIT ?2",
            )?;
            if let Ok(rows) = stmt.query_map(params![match_expr, limit as i64], |row| {
                let id: i64 = row.get(0)?;
                Ok(Note {
                    id: id as u64,
                    time: row.get(1)?,
                    text: row.get(2)?,
                })
            }) {
                for row in rows.flatten() {
                    if seen.insert(row.id) {
                        results.push(row);
                    }
                }
            }
        }

        // 2. LIKE fallback for 2-character terms (or if trigram found fewer than `limit`).
        if results.len() < limit {
            for term in &terms {
                if results.len() >= limit {
                    break;
                }
                let pattern = format!("%{}%", escape_like(term));
                let remaining = (limit - results.len()) as i64;
                let mut stmt = conn.prepare_cached(
                    "SELECT id, time, text
                     FROM notes
                     WHERE text LIKE ?1 ESCAPE '\\'
                     ORDER BY time DESC, id DESC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![pattern, remaining], |row| {
                    let id: i64 = row.get(0)?;
                    Ok(Note {
                        id: id as u64,
                        time: row.get(1)?,
                        text: row.get(2)?,
                    })
                })?;
                for row in rows {
                    let note = row?;
                    if seen.insert(note.id) {
                        results.push(note);
                    }
                }
            }
        }

        Ok(results)
    }

    fn index(&self, note: &Note) -> Result<(), Error> {
        let conn = self.conn.lock().map_err(|_| "memory lock poisoned")?;
        if let Err(error) = conn.execute(
            "INSERT INTO notes_fts(rowid, text) VALUES (?1, ?2)",
            params![note.id as i64, note.text],
        ) {
            self.dirty.store(true, Ordering::Release);
            return Err(error.into());
        }
        Ok(())
    }

    fn remove(&self, note: &Note) -> Result<(), Error> {
        let conn = self.conn.lock().map_err(|_| "memory lock poisoned")?;
        if let Err(error) = conn.execute(
            "INSERT INTO notes_fts(notes_fts, rowid, text) VALUES ('delete', ?1, ?2)",
            params![note.id as i64, note.text],
        ) {
            self.dirty.store(true, Ordering::Release);
            return Err(error.into());
        }
        Ok(())
    }

    fn rebuild(&self) -> Result<(), Error> {
        self.dirty.store(true, Ordering::Release);
        self.rebuild_if_dirty()
    }
}

fn escape_like(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Extract searchable keyword terms from natural-language Chinese and English queries.
///
/// ASCII word runs are kept intact (e.g. `Rust`, `OpenAI`), while continuous non-ASCII runs
/// (such as unspaced Chinese sentences) are split into overlapping 3-character trigrams (or a
/// 2-character bigram when the run is 2 chars long) so FTS5 `trigram` + `bm25` can match relevant
/// notes even when the query is a full natural-language question.
fn extract_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut push_unique = |term: String| {
        if terms.len() < 24 && !terms.iter().any(|t| t == &term) {
            terms.push(term);
        }
    };

    let mut ascii = String::new();
    let mut non_ascii: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, push: &mut dyn FnMut(String)| {
        if buf.len() >= 2 {
            push(std::mem::take(buf));
        } else {
            buf.clear();
        }
    };
    let flush_non_ascii = |buf: &mut Vec<char>, push: &mut dyn FnMut(String)| {
        if buf.len() == 2 {
            push(buf.iter().collect());
        } else if buf.len() >= 3 {
            for win in buf.windows(3) {
                push(win.iter().collect());
            }
        }
        buf.clear();
    };

    for c in query.chars() {
        if c.is_ascii_alphanumeric() {
            flush_non_ascii(&mut non_ascii, &mut push_unique);
            ascii.push(c);
        } else if c.is_alphanumeric() {
            flush_ascii(&mut ascii, &mut push_unique);
            non_ascii.push(c);
        } else {
            flush_ascii(&mut ascii, &mut push_unique);
            flush_non_ascii(&mut non_ascii, &mut push_unique);
        }
    }
    flush_ascii(&mut ascii, &mut push_unique);
    flush_non_ascii(&mut non_ascii, &mut push_unique);
    terms
}
