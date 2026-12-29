//! Reminders and alarms: when they are due, and what is said then. Every device that loads this has all of
//! them and rings by itself, also without the Host.
//!
//! The Host has one record for each ([`record`] tells what is in it and which one counts if two devices have
//! changed the same). The [`Book`] is the copy on this device, with how far it has rung here. The core of
//! the phone uses the same book directly, because the system wakes it while no module runs.

mod book;
mod clock;
mod holiday;
mod record;
mod say;
mod tools;
mod when;

pub use book::{Book, Planned, Ring, Row, Spoken, Trigger};
pub use clock::{Clock, System};
pub use when::When;

use nexus_module::{Call, Change, Command, Context, Error, Event, Loader, Module, Page, Plugin};
use std::{
    collections::HashMap,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    thread,
    time::Duration,
};

pub const REMINDERS: Plugin = Plugin {
    name: "reminders",
    loader: Loader::Client,
    start: |context| {
        let book = Book::open(&context.directory()?)?;
        start(context, book)
    },
};

/// Try again after this long to give the Host what it did not take.
const RETRY: Duration = Duration::from_secs(30);
/// After the start or after the computer has slept, wait this many milliseconds for the Host before making
/// up for what was missed: it may have been answered on another device.
const PATIENCE: i64 = 10_000;
/// It has slept if nothing has happened for this many milliseconds.
const SLEPT: i64 = 60_000;

struct Reminding {
    context: Context,
    book: Book,
    /// What the client is to say, by the number of the reminder. It may have done so.
    saying: HashMap<Option<u64>, String>,
    /// When something happened last, and until when to be patient, on [`Clock::ticks`].
    looked: i64,
    patience: i64,
    /// Wakes the thread that writes to the Host. It ends when this is gone.
    writer: Sender<()>,
    /// What the writer was woken for.
    unsent: Vec<String>,
}

fn start(context: Context, book: Book) -> Result<Box<dyn Module>, Error> {
    context.watch(record::PREFIX)?;
    let (writer, woken) = channel();
    let (own, copy) = (context.clone(), book.clone());
    thread::Builder::new()
        .name("reminders".into())
        .spawn(move || write(&own, &copy, &woken))?;
    let looked = book.clock().ticks();
    Ok(Box::new(Reminding {
        context,
        book,
        saying: HashMap::new(),
        looked,
        patience: looked + PATIENCE,
        writer,
        unsent: Vec::new(),
    }))
}

/// Bring the changes of this device to the Host. It can be slow, and the reminders must not wait for it.
fn write(context: &Context, book: &Book, woken: &Receiver<()>) {
    while !matches!(
        woken.recv_timeout(RETRY),
        Err(RecvTimeoutError::Disconnected)
    ) {
        while woken.try_recv().is_ok() {}
        let write = || -> Result<(), Error> {
            for (key, value) in book.unsent() {
                // The watch brings what is newer.
                let there = context.get(&key)?;
                if !there.is_some_and(|there| record::is_older(&value, &there)) {
                    context.put(&key, value)?;
                }
            }
            for key in book.expired() {
                context.delete(&key)?;
            }
            Ok(())
        };
        if let Err(error) = write() {
            log::info!("the Host gets the reminders later: {error}");
        }
    }
}

impl Reminding {
    /// Say what is due now, and take back what nobody has to hear any more.
    fn go_on(&mut self) {
        let patient = self.looked < self.patience;
        let ring = self.book.ring_but(patient);
        for Spoken { id, text } in ring.into_iter().flat_map(|ring| ring.spoken) {
            // It may still wait for a calm moment.
            self.hush(id);
            match self.context.say(&text) {
                Ok(said) => drop(self.saying.insert(id, said)),
                Err(error) => log::error!("cannot say a reminder: {error}"),
            }
        }
        let open = self.book.open_ids();
        let over = |id: &Option<u64>| id.map_or(open.is_empty(), |id| !open.contains(&id));
        let over: Vec<_> = self.saying.keys().copied().filter(over).collect();
        for id in over {
            self.hush(id);
        }
        let unsent: Vec<_> = self
            .book
            .unsent()
            .iter()
            .map(|it| format!("{it:?}"))
            .collect();
        if unsent != self.unsent {
            self.unsent = unsent;
            let _ = self.writer.send(());
        }
    }

    fn hush(&mut self, id: Option<u64>) {
        if let Some(said) = self.saying.remove(&id) {
            // This cannot fail while the module is open.
            let _ = self.context.hush(&said);
        }
    }
}

impl Module for Reminding {
    fn commands(&self) -> Vec<Command> {
        self.book.commands()
    }

    fn call(&mut self, call: &Call) -> Result<String, Error> {
        let result = self.book.call(call);
        self.go_on();
        Ok(result?)
    }

    fn background(&mut self, _words: &str) -> Option<String> {
        Some(self.book.background())
    }

    fn list(&self) -> Option<Page> {
        Some(self.book.page())
    }

    fn event(&mut self, event: &Event) {
        let ticks = self.book.clock().ticks();
        if ticks - self.looked > SLEPT {
            self.patience = ticks + PATIENCE;
        }
        self.looked = ticks;
        if let Event::Data { change, .. } = event {
            self.book.hear(change);
            if matches!(change, Change::All(_)) {
                self.patience = ticks;
                // It may have tried without a connection.
                let _ = self.writer.send(());
            }
        }
        self.go_on();
    }
}

#[cfg(test)]
mod tests;
