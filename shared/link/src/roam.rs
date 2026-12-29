//! The way of a program that moves, such as the phone: at home it is connected with the Host itself, away
//! from home with the relay, which passes everything on (docs/design.md, section 10).

use crate::{
    LinkError,
    connection::{Answer, Line, Shared, Socket, answer, connect, serve},
    find::{DISCOVERY_PORT, find_each},
};
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashSet},
    fmt,
    net::IpAddr,
    sync::{Arc, Mutex, mpsc as std_mpsc},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_tungstenite::tungstenite::Message;

/// How long to look for the Host in the local network.
const LOOK: Duration = Duration::from_secs(1);
/// How long a Host may take to say who it is.
const WHO: Duration = Duration::from_secs(1);
/// Between two looks at the addresses of this device.
const NETWORK: Duration = Duration::from_secs(3);
/// How often to look once more, with [`NETWORK`] in between: a network that has just come may not lead
/// anywhere yet.
const MORE: u32 = 2;
/// How long the answers of the old connection may take after a new one is there.
const LEAVE: Duration = Duration::from_secs(5);
/// How long a relay may take until it has said whether the Host is there. Then the next one is tried.
const TRY: Duration = Duration::from_secs(5);
/// How often to try all again while the Host is at none.
const AWAY: Duration = Duration::from_secs(60);
/// Why the connection to the relay of another Host ends.
const OTHER: &str = "the relay has another Host";

/// A relay of the user, and the token of this device.
#[derive(Clone, PartialEq, Eq)]
pub struct Relay {
    url: String,
    token: String,
}

impl fmt::Debug for Relay {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Relay({})", self.url)
    }
}

impl Relay {
    /// `url` is `wss://<host>`, or `ws://127.0.0.1:<port>` for tests: anywhere else the token would be
    /// readable on its way.
    pub fn new(url: &str, token: &str) -> Option<Self> {
        let url = url.strip_suffix('/').unwrap_or(url);
        let (secret, place) = match (url.strip_prefix("wss://"), url.strip_prefix("ws://")) {
            (Some(place), _) => (true, place),
            (_, Some(place)) => (false, place),
            _ => return None,
        };
        let (host, port) = match place.rsplit_once(':') {
            Some((host, port)) if !place.ends_with(']') => (host, Some(port)),
            _ => (place, None),
        };
        let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
        let name = !host.is_empty() && host.chars().all(fits);
        let six = host.strip_prefix('[').and_then(|it| it.strip_suffix(']'));
        let good = (name || six.is_some_and(|it| it.parse::<std::net::Ipv6Addr>().is_ok()))
            && port.is_none_or(|it| it.parse::<u16>().is_ok_and(|it| it != 0))
            && (secret || host == "127.0.0.1")
            && !token.is_empty()
            && token.chars().all(|c| c.is_ascii_graphic());
        good.then(|| Self {
            // The Host may write the same address in another way.
            url: url.to_ascii_lowercase(),
            token: token.into(),
        })
    }

    /// Another relay of the same Host, which takes the same token.
    pub fn at(&self, url: &str) -> Option<Self> {
        Self::new(url, &self.token)
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

/// What a program that moves knows of its Host.
#[derive(Clone, Debug)]
pub struct Roam {
    /// Where the Host was the last time (`host:port`). It is asked besides those that are found.
    pub address: Option<String>,
    /// Its `hostId`. No other Host is taken. Before it is known, the one at `address` is; without a relay,
    /// which would tell it, also the only one that is found.
    pub host: Option<String>,
    /// In the order to try them.
    pub relays: Vec<Relay>,
    pub discovery_port: u16,
    /// As in [`crate::Config`].
    pub reconnect_min: Duration,
    pub reconnect_max: Duration,
}

impl Roam {
    pub fn new(address: Option<String>, host: Option<String>, relays: Vec<Relay>) -> Self {
        Self {
            address,
            host,
            relays,
            discovery_port: DISCOVERY_PORT,
            reconnect_min: Duration::from_secs(1),
            reconnect_max: Duration::from_secs(30),
        }
    }
}

/// Why there is no connection at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Nowhere {
    /// This device is in no network.
    NoNetwork,
    /// The Host is not in this network, and no relay is known.
    NoRelay,
    /// The Host is not in this network, and no relay answers that would take this device.
    RelayDown,
    /// No relay knows the token, or not any more.
    Rejected,
    /// The relays have another Host than this device.
    OtherHost,
}

/// Where the Host is.
#[derive(Clone, Debug, PartialEq)]
pub enum Reach {
    /// Connected with the Host itself.
    Home {
        address: String,
        host: Option<String>,
    },
    /// Connected with the relay at `url`, and the Host is, too.
    Relay { host: String, url: String },
    /// Connected with the relay at `url`, but the Host is at none. Calls can be left there.
    HostAway { url: String },
    /// The connection has ended, and another one is looked for.
    Lost { why: String },
    /// None was found. It is tried again.
    Nowhere { reason: Nowhere, why: String },
}

/// What a program that moves is told.
#[derive(Clone, Debug, PartialEq)]
pub enum Roaming {
    Reach(Reach),
    /// The answer to a call that was left at this relay. It comes again until [`crate::Link::seen`].
    Answer {
        relay: String,
        request: String,
        answer: Result<Value, LinkError>,
    },
}

struct Home {
    address: String,
    host: Option<String>,
}

/// Which one of those that answered is it?
fn choose(roam: &Roam, there: &[Home]) -> Option<usize> {
    if roam.host.is_some() {
        return there.iter().position(|it| it.host == roam.host);
    }
    let last = |it: &Home| Some(&it.address) == roam.address.as_ref();
    let same = |it: &Home| it.host == there[0].host && it.host.is_some();
    let only = there.len() == 1 || (!there.is_empty() && there.iter().all(same));
    let only = only && roam.relays.is_empty();
    there.iter().position(last).or(only.then_some(0))
}

/// Look for the Host in the local network.
async fn look(roam: &Roam) -> Option<Home> {
    let (sender, mut found) = mpsc::unbounded_channel();
    if let Some(address) = &roam.address {
        let _ = sender.send(address.clone());
    }
    let port = roam.discovery_port;
    tokio::task::spawn_blocking(move || {
        let _ = find_each(port, LOOK, |address| sender.send(address).is_ok());
    });
    let mut asked = BTreeSet::new();
    let mut asking = FuturesUnordered::new();
    let mut there = Vec::new();
    loop {
        tokio::select! {
            Some(address) = found.recv() => {
                if asked.insert(address.clone()) {
                    asking.push(who(address));
                }
            }
            Some(home) = asking.next() => {
                there.extend(home);
                // Without its number, another one may still be the right one.
                if roam.host.is_some() && let Some(at) = choose(roam, &there) {
                    return Some(there.swap_remove(at));
                }
            }
            else => break,
        }
    }
    let at = choose(roam, &there)?;
    Some(there.swap_remove(at))
}

/// Ask a Host for its `hostId`.
async fn who(address: String) -> Option<Home> {
    let ask = async {
        let mut stream = TcpStream::connect(&address).await.ok()?;
        let request = format!("GET /health HTTP/1.0\r\nHost: {address}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut answer = Vec::new();
        stream.take(64 * 1024).read_to_end(&mut answer).await.ok()?;
        let answer = String::from_utf8(answer).ok()?;
        let (head, body) = answer.split_once("\r\n\r\n")?;
        let good = head.split(' ').nth(1) == Some("200");
        let body: Value = serde_json::from_str(body).ok().filter(|_| good)?;
        Some(body["hostId"].as_str().map(String::from))
    };
    let host = timeout(WHO, ask).await.ok()??;
    Some(Home { address, host })
}

/// The addresses of this device in all its networks.
fn networks() -> BTreeSet<IpAddr> {
    let all = if_addrs::get_if_addrs().unwrap_or_default();
    // Without a network, IPv6 still has those that lead nowhere.
    let leads = |it: &IpAddr| {
        !it.is_loopback() && !matches!(it, IpAddr::V6(it) if it.is_unicast_link_local())
    };
    all.into_iter().map(|it| it.ip()).filter(leads).collect()
}

/// Whether anything leads out of this device. A phone can keep addresses inside the network of its provider
/// while it is offline, so [`networks`] do not tell. This sends nothing: the addresses are those for documentation.
fn leads_out() -> bool {
    let leads = |own: &str, other: &str| {
        std::net::UdpSocket::bind(own).is_ok_and(|socket| socket.connect(other).is_ok())
    };
    leads("0.0.0.0:0", "192.0.2.1:9") || leads("[::]:0", "[2001:db8::1]:9")
}

/// Notify whenever this device gets into another network.
async fn follow(changed: Arc<Notify>) {
    let mut before = networks();
    loop {
        sleep(NETWORK).await;
        let now = networks();
        if now != before {
            before = now;
            changed.notify_one();
        }
    }
}

struct Traveller {
    shared: Arc<Shared>,
    roam: Roam,
    /// `roam.host`, which the relay can tell as well.
    host: Arc<Mutex<Option<String>>>,
    relays: Arc<Mutex<Relays>>,
    tell: std_mpsc::Sender<Roaming>,
    /// The number of the last connection.
    last: u64,
}

/// The relays to try, which the Host can change.
#[derive(Default)]
pub(crate) struct Relays {
    pub all: Vec<Relay>,
    /// Those that have refused the token. They are not asked again before the Host has given the list once
    /// more: it tells all of them of this device, and after a few wrong tokens a relay lets nobody in who
    /// comes from the same place.
    pub rejected: HashSet<String>,
}

/// A connection, and how long it has lasted.
struct Way {
    line: Line,
    served: JoinHandle<String>,
    since: Instant,
    relay: Option<AtRelay>,
}

/// What a connection to a relay has beside that to the Host itself.
struct AtRelay {
    url: String,
    /// Whether the Host is there.
    online: watch::Receiver<bool>,
}

/// A relay that has answered, and what it has said so far.
struct Answering {
    url: String,
    socket: Socket,
    said: Vec<Value>,
    online: bool,
}

/// Connect with a relay, which then says whether the Host is there.
async fn ask(relay: &Relay, known: Option<&str>) -> Result<Answering, (Nowhere, String)> {
    let down = |why: &str| (Nowhere::RelayDown, why.to_owned());
    let asking = async {
        let url = format!("{}/api/link", relay.url);
        let connecting = connect(&url, Some(&relay.token)).await;
        let mut socket = connecting.map_err(|refusal| match refusal.status {
            Some(401 | 403) => (Nowhere::Rejected, refusal.why),
            _ => (Nowhere::RelayDown, refusal.why),
        })?;
        let mut said: Vec<Value> = Vec::new();
        loop {
            let text = match socket.next().await {
                None | Some(Ok(Message::Close(_))) => return Err(down("the relay hung up")),
                Some(Err(error)) => return Err(down(&error.to_string())),
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(_)) => continue,
            };
            said.extend(serde_json::from_str::<Value>(&text));
            let Some(there) = said.last().and_then(|frame| frame.get("host")) else {
                continue;
            };
            if is_other(there, known) {
                return Err((Nowhere::OtherHost, OTHER.into()));
            }
            return Ok(Answering {
                url: relay.url.clone(),
                online: there["online"] == true,
                socket,
                said,
            });
        }
    };
    let asked = timeout(TRY, asking).await;
    asked.unwrap_or_else(|_| Err(down("no answer")))
}

/// Whether a relay names another Host than the one that is known.
fn is_other(there: &Value, known: Option<&str>) -> bool {
    let id = there["id"].as_str().unwrap_or_default();
    !id.is_empty() && known.is_some_and(|it| it != id)
}

/// Why no relay will do, from why each of them does not.
fn why_none(all: Vec<(Nowhere, String)>) -> (Nowhere, String) {
    let down = all.iter().any(|(it, _)| *it == Nowhere::RelayDown);
    let same = all.iter().all(|(it, _)| *it == Nowhere::OtherHost);
    let reason = match (down, same) {
        (true, _) => Nowhere::RelayDown,
        (_, true) => Nowhere::OtherHost,
        _ => Nowhere::Rejected,
    };
    let texts: Vec<_> = all.into_iter().map(|(_, why)| why).collect();
    (reason, texts.join("; "))
}

/// Take back a call at a relay to which there is no connection.
pub(crate) async fn drop_at(relay: &Relay, request: &str) -> Result<Answer, LinkError> {
    let asking = async {
        let url = format!("{}/api/link", relay.url);
        let connecting = connect(&url, Some(&relay.token)).await;
        let mut socket = connecting.map_err(|refusal| match refusal.status {
            Some(status) => LinkError::Refused {
                status,
                error: refusal.why,
            },
            None => LinkError::NotConnected,
        })?;
        let frame = json!({"id": 1, "drop": request}).to_string();
        let sent = socket.send(Message::text(frame)).await;
        sent.map_err(|_| LinkError::Lost)?;
        while let Some(Ok(message)) = socket.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let mut frame: Value = serde_json::from_str(&text).unwrap_or_default();
            if frame["id"] == 1 {
                let status = frame["status"].as_u64().unwrap_or_default() as u16;
                let body = frame["body"].take();
                return Ok(Answer { status, body });
            }
        }
        Err(LinkError::Lost)
    };
    let asked = timeout(TRY, asking).await;
    asked.unwrap_or(Err(LinkError::NotConnected))
}

pub(crate) async fn run(
    shared: Arc<Shared>,
    roam: Roam,
    relays: Arc<Mutex<Relays>>,
    tell: std_mpsc::Sender<Roaming>,
    again: Arc<Notify>,
) {
    tokio::spawn(follow(again.clone()));
    let (shortest, longest) = (roam.reconnect_min, roam.reconnect_max);
    let mut traveller = Traveller {
        shared,
        host: Arc::new(Mutex::new(roam.host.clone())),
        roam,
        relays,
        tell,
        last: 0,
    };
    let mut pause = shortest;
    loop {
        let way = match traveller.home().await {
            Some(way) => Ok(way),
            None => match traveller.relay(None).await {
                Ok(found) => found.map(|it| traveller.enter(it)).ok_or_else(|| {
                    // Only a relay that is in use already makes it none.
                    (Nowhere::NoRelay, String::new())
                }),
                Err(why) => Err(why),
            },
        };
        match way {
            Ok(way) => {
                let (why, since) = traveller.travel(way, &again).await;
                if why != OTHER {
                    traveller.reach(Reach::Lost { why });
                }
                if since.elapsed() >= longest {
                    pause = shortest;
                    // Whoever leaves the house wants to go on at once.
                    continue;
                }
            }
            Err((reason, why)) => traveller.reach(Reach::Nowhere { reason, why }),
        }
        tokio::select! {
            _ = sleep(pause) => pause = (pause * 2).min(longest),
            _ = again.notified() => pause = shortest,
        }
    }
}

impl Traveller {
    fn reach(&self, reach: Reach) {
        let _ = self.tell.send(Roaming::Reach(reach));
    }

    /// A new connection, and where its frames go in and come out.
    fn line(
        &mut self,
    ) -> (
        Line,
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedReceiver<String>,
    ) {
        let (sender, frames) = mpsc::unbounded_channel();
        self.last += 1;
        (Line::new(self.last, sender.downgrade()), sender, frames)
    }

    fn begin(
        &self,
        line: Line,
        socket: Socket,
        frames: mpsc::UnboundedReceiver<String>,
        other: impl FnMut(Value) -> Option<String> + Send + 'static,
        relay: Option<AtRelay>,
    ) -> Way {
        let (shared, own) = (self.shared.clone(), line.clone());
        let served = tokio::spawn(async move {
            let why = serve(&shared, socket, frames, &own, other).await;
            shared.disconnected(own.number);
            why
        });
        Way {
            line,
            served,
            since: Instant::now(),
            relay,
        }
    }

    /// Connect with the Host itself, if it is in this network. A connection that is there already goes on
    /// until its last answers have come.
    async fn home(&mut self) -> Option<Way> {
        self.roam.host.clone_from(&self.host.lock().unwrap());
        self.roam
            .relays
            .clone_from(&self.relays.lock().unwrap().all);
        let Home { address, host } = look(&self.roam).await?;
        let url = format!("ws://{address}/api/link");
        let socket = connect(&url, None).await.ok()?;
        let (line, sender, frames) = self.line();
        let way = self.begin(line, socket, frames, |_| None, None);
        self.shared.connected(sender, self.last);
        self.roam.address = Some(address.clone());
        if host.is_some() {
            self.host.lock().unwrap().clone_from(&host);
        }
        self.reach(Reach::Home { address, host });
        Some(way)
    }

    /// Try the relays in their order until the Host is at one. If it is at none, the first one that answers
    /// has to do. `here` is the one that is in use, where the Host is not; None if it stays that one.
    async fn relay(&self, here: Option<&str>) -> Result<Option<Answering>, (Nowhere, String)> {
        let relays = self.relays.lock().unwrap().all.clone();
        let none = |reason| Err((reason, String::new()));
        let local = |it: &Relay| it.url.starts_with("ws://");
        if !relays.iter().any(local) && !leads_out() {
            return none(Nowhere::NoNetwork);
        }
        if relays.is_empty() {
            return none(Nowhere::NoRelay);
        }
        let known = self.host.lock().unwrap().clone();
        let mut without = None;
        let mut why = Vec::new();
        for relay in &relays {
            if here == Some(&relay.url) {
                without.get_or_insert(None);
                continue;
            }
            if self.relays.lock().unwrap().rejected.contains(&relay.url) {
                why.push((Nowhere::Rejected, String::new()));
                continue;
            }
            match ask(relay, known.as_deref()).await {
                Ok(it) if it.online => return Ok(Some(it)),
                Ok(it) => {
                    without.get_or_insert(Some(it));
                }
                Err(refusal) => {
                    if refusal.0 == Nowhere::Rejected {
                        let mut relays = self.relays.lock().unwrap();
                        relays.rejected.insert(relay.url.clone());
                    }
                    why.push(refusal);
                }
            }
        }
        without.ok_or_else(|| why_none(why))
    }

    /// Go on with this relay.
    fn enter(&mut self, relay: Answering) -> Way {
        let Answering {
            url, socket, said, ..
        } = relay;
        let (line, sender, frames) = self.line();
        let (shared, tell, host) = (self.shared.clone(), self.tell.clone(), self.host.clone());
        let (own, back, at) = (line.number, sender.downgrade(), url.clone());
        let (online, mut there) = watch::channel(false);
        let other = move |mut frame: Value| {
            if let Some(later) = frame.get_mut("later") {
                let status = later["status"].as_u64().unwrap_or_default() as u16;
                let body = later["body"].take();
                let _ = tell.send(Roaming::Answer {
                    relay: at.clone(),
                    request: later["requestId"].as_str().unwrap_or_default().into(),
                    answer: answer(Ok(Answer { status, body })),
                });
            }
            let there = frame.get("host").filter(|_| shared.has_relay(own))?;
            let mut known = host.lock().unwrap();
            if is_other(there, known.as_deref()) {
                let (reason, why) = (Nowhere::OtherHost, OTHER.into());
                let _ = tell.send(Roaming::Reach(Reach::Nowhere { reason, why }));
                return Some(OTHER.into());
            }
            let is_there = there["online"] == true;
            let reach = if is_there {
                let id = there["id"].as_str().unwrap_or_default();
                *known = Some(id.into());
                shared.connected(back.upgrade()?, own);
                Reach::Relay {
                    host: id.into(),
                    url: at.clone(),
                }
            } else {
                shared.away(own);
                Reach::HostAway { url: at.clone() }
            };
            let _ = tell.send(Roaming::Reach(reach));
            online.send_replace(is_there);
            None
        };
        self.shared.relay(url.clone(), sender, own);
        for frame in said {
            other(frame);
        }
        // Only what changes from here on is news.
        there.mark_unchanged();
        let at = AtRelay { url, online: there };
        self.begin(line, socket, frames, other, Some(at))
    }

    /// Go on with this connection until there is none any more. On the way, the Host itself is better than
    /// a relay, and a relay with the Host is better than one without it. Returns why the connection ended,
    /// and since when it was there.
    async fn travel(&mut self, mut way: Way, again: &Notify) -> (String, Instant) {
        let mut more = MORE;
        // All the relays have just been tried.
        let mut next = Instant::now() + AWAY;
        loop {
            let away = !way.relay.as_ref().is_none_or(|it| *it.online.borrow());
            let on_the_way = way.relay.is_some();
            let changed = async {
                match &mut way.relay {
                    Some(it) => it.online.changed().await.is_ok(),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                why = &mut way.served => return (why.unwrap_or_default(), way.since),
                _ = again.notified() => {
                    way.line.check();
                    more = MORE;
                    next = Instant::now();
                }
                // The Host has just come or gone.
                true = changed => next = Instant::now(),
                _ = sleep_until(next), if away => {}
                _ = sleep(NETWORK), if on_the_way && more > 0 => more -= 1,
            }
            let Some(at) = &way.relay else {
                continue;
            };
            let (url, online) = (at.url.clone(), at.online.clone());
            if let Some(new) = self.home().await {
                let (shared, old) = (self.shared.clone(), way.line.number);
                tokio::spawn(async move {
                    sleep(LEAVE).await;
                    shared.disconnected(old);
                });
                way = new;
                continue;
            }
            if *online.borrow() || Instant::now() < next {
                continue;
            }
            let found = self.relay(Some(&url)).await;
            next = Instant::now() + AWAY;
            // Meanwhile the Host may have come here.
            if !*online.borrow()
                && let Ok(Some(better)) = found
            {
                way = self.enter(better);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_goes_only_where_nobody_can_read_it() {
        for good in [
            "wss://relay.example.org",
            "wss://relay.example.org:8443/",
            "wss://[2001:db8::1]:8443",
            "ws://127.0.0.1:27608",
        ] {
            assert!(Relay::new(good, "secret").is_some(), "{good}");
        }
        for bad in [
            "ws://relay.example.org",
            "ws://192.168.1.2:27608",
            "ws://127.0.0.1.example.org",
            "ws://localhost:27608",
            "https://relay.example.org",
            "wss://user@relay.example.org",
            "wss://relay.example.org/path",
            "wss://relay.example.org:0",
            "wss://",
        ] {
            assert_eq!(Relay::new(bad, "secret"), None, "{bad}");
        }
        assert_eq!(Relay::new("wss://relay.example.org", "a\r\nb"), None);
        let relay = Relay::new("wss://relay.example.org", "secret").unwrap();
        assert!(!format!("{relay:?}").contains("secret"));
    }

    #[test]
    fn only_the_own_host_is_taken() {
        let home = |address: &str, host: &str| Home {
            address: address.into(),
            host: Some(host.into()),
        };
        let there = [home("a", "1"), home("b", "2")];
        let roam = |address: Option<&str>, host: Option<&str>| {
            Roam::new(address.map(Into::into), host.map(Into::into), Vec::new())
        };
        assert_eq!(choose(&roam(Some("a"), Some("2")), &there), Some(1));
        assert_eq!(choose(&roam(Some("a"), Some("3")), &there), None);
        // Before it has said who it is.
        assert_eq!(choose(&roam(Some("b"), None), &there), Some(1));
        assert_eq!(choose(&roam(Some("c"), None), &there), None);
        assert_eq!(choose(&roam(Some("c"), None), &there[..1]), Some(0));
        assert_eq!(choose(&roam(None, None), &[]), None);
        let mut away = roam(None, None);
        away.relays
            .extend(Relay::new("wss://relay.example.org", "secret"));
        assert_eq!(choose(&away, &there[..1]), None);
    }
}
