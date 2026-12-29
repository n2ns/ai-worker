//! The notes in memory, to recall them without the Host.

use crate::search::{FtsRetriever, Retriever};
use nexus_core::{Error, Exchange, Note, Recall};
use rusqlite::{Connection, Row, params};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

/// Hard caps on recalled notes injected into the system prompt.
const MAX_RECALLED_SEARCH: usize = 5;
const MAX_RECALLED_RECENT: usize = 3;
const MAX_RECALLED_TOTAL: usize = 8;
const MAX_RECALLED_CHARS: usize = 1200;

pub struct Notes {
    conn: Arc<Mutex<Connection>>,
    retriever: Arc<dyn Retriever>,
}

impl Notes {
    pub fn new() -> Result<Self, Error> {
        let conn = connect()?;
        let retriever = Arc::new(FtsRetriever::new(conn.clone()));
        Ok(Self { conn, retriever })
    }

    /// With another way to find them.
    #[cfg(test)]
    pub fn with_retriever(retriever: Arc<dyn Retriever>) -> Result<Self, Error> {
        let conn = connect()?;
        Ok(Self { conn, retriever })
    }

    /// Have these instead of all there were.
    pub fn replace(&self, notes: &[Note]) -> Result<(), Error> {
        {
            let mut conn = self.conn.lock().map_err(|_| "memory lock poisoned")?;
            let all = conn.transaction()?;
            all.execute("DELETE FROM notes", [])?;
            for note in notes {
                insert(&all, note)?;
            }
            all.commit()?;
        }
        self.retriever.rebuild()
    }

    pub fn add(&self, note: &Note) -> Result<(), Error> {
        self.remove(note.id)?;
        insert(
            &*self.conn.lock().map_err(|_| "memory lock poisoned")?,
            note,
        )?;
        self.retriever.index(note)
    }

    pub fn remove(&self, id: u64) -> Result<(), Error> {
        let sql = "SELECT id, time, text FROM notes WHERE id = ?1";
        let Some(note) = self.read(sql, id as i64)?.pop() else {
            return Ok(());
        };
        self.conn
            .lock()
            .map_err(|_| "memory lock poisoned")?
            .execute("DELETE FROM notes WHERE id = ?1", params![id as i64])?;
        self.retriever.remove(&note)
    }

    /// Those that have to do with this, the best first.
    pub fn search(&self, query: &str) -> Result<Vec<Note>, Error> {
        if query.trim().is_empty() {
            return self.notes();
        }
        let found = self.retriever.search(query, 200)?;
        if !found.is_empty() {
            return Ok(found);
        }
        // The index skips single characters, including one-character Chinese words.
        self.containing(query)
    }

    /// Those with exactly these words in them.
    pub fn containing(&self, words: &str) -> Result<Vec<Note>, Error> {
        let words = words.trim().to_lowercase();
        let mut notes = self.notes()?;
        notes.retain(|note| note.text.to_lowercase().contains(&words));
        Ok(notes)
    }

    fn recent(&self, limit: i64) -> Result<Vec<Note>, Error> {
        let sql = "SELECT id, time, text FROM notes ORDER BY time DESC, id DESC LIMIT ?1";
        self.read(sql, limit)
    }

    fn read(&self, sql: &str, value: i64) -> Result<Vec<Note>, Error> {
        let conn = self.conn.lock().map_err(|_| "memory lock poisoned")?;
        let mut stmt = conn.prepare_cached(sql)?;
        let note = |row: &Row| {
            let id: i64 = row.get(0)?;
            Ok(Note {
                id: id as u64,
                time: row.get(1)?,
                text: row.get(2)?,
            })
        };
        let notes = stmt
            .query_map(params![value], note)?
            .collect::<Result<_, _>>();
        Ok(notes?)
    }
}

impl Recall for Notes {
    fn recall(&self, query: &str) -> Result<Vec<Note>, Error> {
        let mut combined = Vec::new();
        let mut seen = HashSet::new();
        let mut total_chars = 0usize;
        let mut push_note = |note: Note| {
            if combined.len() >= MAX_RECALLED_TOTAL || !seen.insert(note.id) {
                return;
            }
            let len = note.text.chars().count();
            if total_chars + len > MAX_RECALLED_CHARS && !combined.is_empty() {
                return;
            }
            total_chars += len;
            combined.push(note);
        };
        for note in self.retriever.search(query, MAX_RECALLED_SEARCH)? {
            push_note(note);
        }
        for note in self.recent(MAX_RECALLED_RECENT as i64)? {
            push_note(note);
        }
        Ok(combined)
    }

    fn notes(&self) -> Result<Vec<Note>, Error> {
        self.recent(-1)
    }

    fn recent_exchanges(&self, _: usize, _: i64) -> Result<Vec<Exchange>, Error> {
        Err("the exchanges are in the Host".into())
    }

    fn remember(&self, _: Exchange) -> Result<(), Error> {
        Err("the exchanges are in the Host".into())
    }
}

fn insert(conn: &Connection, note: &Note) -> Result<(), Error> {
    conn.prepare_cached("INSERT INTO notes (id, time, text) VALUES (?1, ?2, ?3)")?
        .execute(params![note.id as i64, note.time, note.text])?;
    Ok(())
}

fn connect() -> Result<Arc<Mutex<Connection>>, Error> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE notes (
             id INTEGER PRIMARY KEY,
             time INTEGER NOT NULL,
             text TEXT NOT NULL
         );
         CREATE INDEX notes_time ON notes(time, id);
         CREATE VIRTUAL TABLE notes_fts USING fts5(
             text,
             content='notes',
             content_rowid='id',
             tokenize='trigram'
         );",
    )?;
    Ok(Arc::new(Mutex::new(conn)))
}
