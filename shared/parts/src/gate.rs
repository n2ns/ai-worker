//! Keeps requests to one service apart while Mr Six is developed. Every request to a model passes
//! here, and all programs on this computer that send them share the times, so that several tests at
//! once do not add up either. After a 429, whoever pays for that request gets nothing from the service
//! until its time is over: each ChatGPT account for itself, and all API keys together, because they
//! often share their limits.
//!
//! On from the start, so that a test needs to do nothing for it. The app turns it off for a user who
//! does not debug.

use nexus_core::Error;
use reqwest::Url;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{ErrorKind, Read, Seek, Write},
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Nobody can set less than this.
const LEAST: Duration = Duration::from_secs(5);
/// For how long a service is left alone after its first 429 in a row, unless it says so itself. This
/// doubles with every further one.
const REST: Duration = Duration::from_secs(30);
const LONGEST_REST: Duration = Duration::from_secs(10 * 60);
/// The most that a service can ask for.
const LONGEST_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// Who pays with an API key, whichever it is.
pub const KEYS: &str = "key";

/// In milliseconds. 0 is no limit.
static GAP: AtomicU64 = AtomicU64::new(6000);

/// How far apart the requests to one service are from now on. None for no limit.
pub fn space_requests(gap: Option<Duration>) {
    let gap = gap.map_or(0, |gap| gap.max(LEAST).as_millis() as u64);
    GAP.store(gap, Relaxed);
}

/// How many requests of [`Place::First`] wait for each service, by its file. The conversation and the
/// tasks have their own [`Gate`] to the same service. Other programs do not know.
static FIRST: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

/// Who goes first when several requests of this program wait.
#[derive(Clone, Copy, PartialEq)]
pub enum Place {
    /// The user waits for it.
    First,
    /// It is for work in the background, and waits until nobody else does.
    Behind,
}

/// As long as it is there, those behind let it go first.
pub struct Waits<'a>(&'a Gate);

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        let mut first = FIRST.lock().unwrap();
        if let Some(count) = first.get_mut(&self.0.file) {
            *count -= 1;
            if *count == 0 {
                first.remove(&self.0.file);
            }
        }
    }
}

/// The way to one service.
pub struct Gate {
    host: String,
    file: PathBuf,
    /// Only tests have their own.
    gap: Option<Duration>,
}

/// What a request has to do now.
#[derive(Debug, PartialEq)]
pub enum Turn {
    Go,
    /// Ask again after this long.
    Wait(Duration),
    /// The service said 429, and this much of its time is left.
    Rest(Duration),
}

/// What the two files have.
struct Times {
    /// No request before this, in milliseconds since 1970. It is for everybody.
    next: u64,
    /// By who pays.
    rests: BTreeMap<String, Rest>,
}

#[derive(Clone, Copy, Default)]
struct Rest {
    /// No request before this, in milliseconds since 1970.
    until: u64,
    /// How often in a row the service said 429.
    refusals: u32,
}

impl Times {
    fn read(next: &str, rests: &str) -> Self {
        let mut words = next.split_whitespace();
        let mut number = || words.next().and_then(|it| it.parse().ok()).unwrap_or(0);
        let (next, refusals): (u64, u64) = (number(), number());
        let rest = |line: &str| {
            let mut words = line.split(' ');
            let payer = words.next()?.into();
            let until = words.next()?.parse().ok()?;
            let refusals = words.next()?.parse().ok()?;
            Some((payer, Rest { until, refusals }))
        };
        let mut rests: BTreeMap<_, _> = rests.lines().filter_map(rest).collect();
        // An older Mr Six has met a 429. It did not tell who paid, which mostly was a key.
        if let Ok(refusals @ 1..) = u32::try_from(refusals) {
            let rest: &mut Rest = rests.entry(KEYS.into()).or_default();
            rest.until = rest.until.max(next);
            rest.refusals = rest.refusals.max(refusals);
        }
        Self { next, rests }
    }

    fn rests(&self) -> String {
        let rests = self.rests.iter();
        rests
            .map(|(payer, Rest { until, refusals })| format!("{payer} {until} {refusals}\n"))
            .collect()
    }
}

impl Gate {
    /// None for a service on this computer, which nobody has to spare.
    pub fn to(url: &str) -> Option<Self> {
        let url = Url::parse(url).ok()?;
        let host = url.host_str()?;
        if matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
            return None;
        }
        Some(Self::at(std::env::temp_dir().join("nexus-requests"), host))
    }

    fn at(directory: PathBuf, host: &str) -> Self {
        let name: String = host
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Self {
            host: host.into(),
            file: directory.join(name),
            gap: None,
        }
    }

    #[cfg(test)]
    pub fn for_test(directory: PathBuf, gap: Duration) -> Self {
        Self {
            gap: Some(gap),
            ..Self::at(directory, "test")
        }
    }

    fn gap(&self) -> Option<Duration> {
        let gap = Duration::from_millis(GAP.load(Relaxed));
        self.gap.or((!gap.is_zero()).then_some(gap))
    }

    /// A request that the user waits for has come. Keep the result until it may leave.
    pub fn wait_first(&self) -> Waits<'_> {
        *FIRST.lock().unwrap().entry(self.file.clone()).or_default() += 1;
        Waits(self)
    }

    /// Whether one behind has to let another one go first.
    pub fn gives_way(&self) -> bool {
        self.gap().is_some() && FIRST.lock().unwrap().contains_key(&self.file)
    }

    /// Before each request. With [`Turn::Go`], the next one has to wait from now on. `payer` is a word
    /// for who pays, which is in the file and so must be no secret.
    pub fn turn(&self, payer: &str) -> Result<Turn, Error> {
        let Some(gap) = self.gap() else {
            return Ok(Turn::Go);
        };
        self.change(|times, now| {
            // The clock may have been set back.
            let left =
                |until: u64, longest| Duration::from_millis(until.saturating_sub(now)).min(longest);
            let rest = times.rests.get(payer).copied().unwrap_or_default();
            let rest = left(rest.until, LONGEST_WAIT);
            if rest > gap {
                return Turn::Rest(rest);
            }
            let left = left(times.next, gap).max(rest);
            if left.is_zero() {
                times.next = now + gap.as_millis() as u64;
                Turn::Go
            } else {
                Turn::Wait(left)
            }
        })
    }

    /// The service said 429 and perhaps for how long. Returns how long this payer leaves it alone.
    pub fn refused(&self, payer: &str, wait: Option<Duration>) -> Option<Duration> {
        self.gap()?;
        let rest = self.change(|times, now| {
            let times = times.rests.entry(payer.into()).or_default();
            let doubled = (REST * 2_u32.pow(times.refusals.min(10))).min(LONGEST_REST);
            let rest = wait.map_or(doubled, |wait| wait.min(LONGEST_WAIT));
            times.refusals += 1;
            times.until = times.until.max(now + rest.as_millis() as u64);
            log::warn!(
                "{} said 429 for the time {} in a row, so {payer} does not ask it for {} s",
                self.host,
                times.refusals,
                rest.as_secs()
            );
            rest
        });
        self.known(rest)
    }

    /// The service has given all of its answer.
    pub fn accepted(&self, payer: &str) {
        if self.gap().is_some() {
            // Another request may have been refused meanwhile, so its time stays.
            self.known(self.change(|times, now| {
                times
                    .rests
                    .retain(|name, rest| name != payer || rest.until > now);
            }));
        }
    }

    fn known<T>(&self, result: Result<T, Error>) -> Option<T> {
        let log = |error: &Error| log::error!("cannot keep the times of {}: {error}", self.host);
        result.inspect_err(log).ok()
    }

    /// Nobody else reads or writes the file meanwhile.
    fn change<T>(&self, change: impl FnOnce(&mut Times, u64) -> T) -> Result<T, Error> {
        if let Some(directory) = self.file.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.file)?;
        file.lock()?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        // This one is apart, because an older Mr Six would drop it. The lock is for both.
        let mut path = self.file.clone().into_os_string();
        path.push("-rests");
        let old = match std::fs::read_to_string(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            text => text?,
        };
        let mut times = Times::read(&text, &old);
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
        // It is later if an older Mr Six has met a 429, or if the clock has been set back.
        let gap = self.gap().unwrap_or_default().as_millis() as u64;
        times.next = times.next.min(now + gap);
        let result = change(&mut times, now);
        let rests = times.rests();
        if rests != old {
            std::fs::write(path, rests)?;
        }
        file.rewind()?;
        file.set_len(0)?;
        // An older Mr Six reads the 0 as how often in a row there was a 429.
        write!(file, "{} 0", times.next)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_is_left_alone_after_a_429() {
        let directory = std::env::temp_dir().join(format!("nexus-gate-{}", std::process::id()));
        // Longer than it takes to write the file.
        let gate = || Gate::for_test(directory.clone(), Duration::from_secs(5));
        assert_eq!(gate().turn("key").unwrap(), Turn::Go);
        assert!(matches!(gate().turn("key").unwrap(), Turn::Wait(_)));
        for seconds in [30, 60, 120, 240, 480, 600, 600] {
            assert_eq!(
                gate().refused("key", None),
                Some(Duration::from_secs(seconds))
            );
        }
        // Also for another program.
        let Turn::Rest(left) = gate().turn("key").unwrap() else {
            panic!("not left alone");
        };
        assert!(left > Duration::from_secs(590));
        gate().accepted("key");
        assert_eq!(
            gate().refused("key", Some(Duration::from_secs(7))),
            Some(Duration::from_secs(7))
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn only_the_one_who_pays_rests_but_all_keep_their_distance() {
        let directory = std::env::temp_dir().join(format!("nexus-payers-{}", std::process::id()));
        let gap = Duration::from_millis(300);
        let gate = || Gate::for_test(directory.clone(), gap);
        gate().refused("one", Some(Duration::from_secs(60)));
        assert!(matches!(gate().turn("one").unwrap(), Turn::Rest(_)));
        assert_eq!(gate().turn("key").unwrap(), Turn::Go);
        let Turn::Wait(left) = gate().turn("two").unwrap() else {
            panic!("no distance");
        };
        assert!(left <= gap);
        std::thread::sleep(left);
        assert_eq!(gate().turn("two").unwrap(), Turn::Go);
        // What another one is given does not end the rest.
        gate().accepted("two");
        assert!(matches!(gate().turn("one").unwrap(), Turn::Rest(_)));
        assert_eq!(gate().refused("one", None), Some(REST * 2));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn an_answer_does_not_end_the_rest_after_a_later_429() {
        let directory = std::env::temp_dir().join(format!("nexus-late-{}", std::process::id()));
        let gap = Duration::from_millis(20);
        let gate = || Gate::for_test(directory.clone(), gap);
        gate().refused(KEYS, Some(Duration::from_secs(60)));
        gate().accepted(KEYS);
        std::thread::sleep(gap * 2);
        assert!(matches!(gate().turn(KEYS).unwrap(), Turn::Rest(_)));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn an_older_mr_six_neither_blocks_nor_drops_a_rest() {
        let directory = std::env::temp_dir().join(format!("nexus-older-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let gate = || Gate::for_test(directory.clone(), Duration::from_millis(300));
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let later = now.as_millis() as u64 + 60_000;
        std::fs::write(&gate().file, format!("{later} 1")).unwrap();
        assert!(matches!(gate().turn(KEYS).unwrap(), Turn::Rest(_)));
        let Turn::Wait(left) = gate().turn("one").unwrap() else {
            panic!("no distance");
        };
        std::thread::sleep(left);
        assert_eq!(gate().turn("one").unwrap(), Turn::Go);
        // It writes only its own file.
        std::fs::write(&gate().file, "0 0").unwrap();
        assert!(matches!(gate().turn(KEYS).unwrap(), Turn::Rest(_)));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn only_services_elsewhere_are_spared() {
        for url in [
            "http://localhost:1/v1",
            "http://127.0.0.1/v1",
            "http://[::1]:2/v1",
            "",
        ] {
            assert!(Gate::to(url).is_none(), "{url}");
        }
        assert!(Gate::to("https://example.com/v1").is_some_and(|gate| gate.gap().is_some()));
    }
}
