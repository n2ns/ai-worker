//! What is in the Host, and under which keys.
//!
//! | Key | Value |
//! | --- | --- |
//! | `era` | A random name. Clearing the memory gives it a new one, and what is under another one is gone at once, whoever writes it later. |
//! | `note/<era>/<hash of the text>` | One thing to remember, so that the same text is there only once. |
//! | `talk/<era>/<time>-<client>-<number>` | An exchange that nothing was made of yet. |
//! | `turn/<client>` | This client makes notes of the exchanges now, see [`crate::distill`]. |

use nexus_core::{Exchange, Note};
use nexus_module::{Context, Error};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    hash::{BuildHasher, RandomState},
    time::{SystemTime, UNIX_EPOCH},
};

pub const ERA: &str = "era";
pub const NOTE: &str = "note/";
pub const TALK: &str = "talk/";
pub const TURN: &str = "turn/";

/// The era before the memory was cleared for the first time.
pub const FIRST: &str = "0";

pub fn era_of(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or(FIRST).into()
}

/// The era now, as the Host has it.
pub fn era(context: &Context) -> Result<String, Error> {
    Ok(era_of(context.get(ERA)?.as_ref()))
}

/// Everything of this kind and era begins with this.
pub fn within(kind: &str, era: &str) -> String {
    format!("{kind}{era}/")
}

#[derive(Serialize, Deserialize)]
struct StoredNote {
    time: i64,
    text: String,
}

/// A note with the number that its text always has.
pub fn note(text: String, time: i64) -> Note {
    // FNV-1a, because the numbers have to be the same in every version.
    let id = text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    Note { id, time, text }
}

pub fn note_key(era: &str, id: u64) -> String {
    format!("{}{id:016x}", within(NOTE, era))
}

pub fn note_value(note: &Note) -> Value {
    json!({"time": note.time, "text": note.text})
}

/// None if it is of another era, or not readable.
pub fn read_note(era: &str, key: &str, value: &Value) -> Option<Note> {
    let id = key.strip_prefix(&within(NOTE, era))?;
    let StoredNote { time, text } = StoredNote::deserialize(value).ok()?;
    let id = u64::from_str_radix(id, 16).ok()?;
    Some(Note { id, time, text })
}

#[derive(Serialize, Deserialize)]
struct StoredTalk {
    time: i64,
    user: String,
    assistant: String,
}

pub fn talk_value(talk: &Exchange) -> Value {
    json!({"time": talk.time, "user": talk.user, "assistant": talk.assistant})
}

pub fn read_talk(value: &Value) -> Option<Exchange> {
    let talk = StoredTalk::deserialize(value).ok()?;
    Some(Exchange {
        time: talk.time,
        user: talk.user,
        assistant: talk.assistant,
    })
}

pub fn random() -> u64 {
    RandomState::new().hash_one(0)
}

/// In seconds since 1970.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}
