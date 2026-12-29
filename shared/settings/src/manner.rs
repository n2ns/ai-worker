//! How much 老六 says, and when he keeps his voice down.

use serde::{Deserialize, Serialize};

const DAY: u16 = 24 * 60;

/// How much he says in an answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Style {
    Short,
    #[default]
    Normal,
    Detailed,
}

/// The time of each day when he does not speak up on his own, in minutes since midnight by the clock
/// of the computer. It may go past midnight, and the same time twice is the whole day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Quiet {
    pub on: bool,
    pub from: u16,
    pub to: u16,
}

impl Default for Quiet {
    fn default() -> Self {
        Self {
            on: false,
            from: 22 * 60,
            to: 8 * 60,
        }
    }
}

/// It has edits of its own, so [`Config::update`](crate::Config::update) leaves it as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Manner {
    #[serde(skip_serializing_if = "is_usual")]
    pub style: Style,
    #[serde(skip_serializing_if = "is_usual")]
    pub quiet: Quiet,
    /// Make a short sound when somebody wakes him by his name.
    #[serde(skip_serializing_if = "is_on")]
    pub chime: bool,
}

impl Default for Manner {
    fn default() -> Self {
        Self {
            style: Style::default(),
            quiet: Quiet::default(),
            chime: true,
        }
    }
}

impl Manner {
    /// The user can write any number into the file.
    pub(crate) fn tidy(mut self) -> Self {
        self.quiet.from %= DAY;
        self.quiet.to %= DAY;
        self
    }
}

fn is_usual<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

fn is_on(value: &bool) -> bool {
    *value
}
