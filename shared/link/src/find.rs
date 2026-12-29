//! Finds the Hosts in the local network. One that is open to it answers the query of
//! contract/hook.json on the discovery port.

use serde_json::Value;
use std::{
    collections::HashSet,
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

/// Where the programs of this repository look for a Host: `discoveryPort` in its settings.json has to be
/// this. The n2n-nexus that is still in use answers the same query at 5688, and must not be found.
pub const DISCOVERY_PORT: u16 = 5799;

const CONTRACT: &str = include_str!("../../../contract/hook.json");

/// The addresses (`host:port`) of all Hosts that answer within this time. An error means that not one
/// query could be sent.
pub fn find(port: u16, wait: Duration) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    find_each(port, wait, |address| {
        found.push(address);
        true
    })?;
    Ok(found)
}

/// Each address as soon as it answers, once, until `take` returns false.
pub(crate) fn find_each(
    port: u16,
    wait: Duration,
    take: impl FnMut(String) -> bool,
) -> io::Result<()> {
    let own: Vec<_> = if_addrs::get_if_addrs()?
        .into_iter()
        .filter_map(|one| match one.addr {
            if_addrs::IfAddr::V4(one) => Some(one),
            if_addrs::IfAddr::V6(_) => None,
        })
        .collect();
    let mut targets = HashSet::from([Ipv4Addr::BROADCAST, Ipv4Addr::LOCALHOST]);
    targets.extend(
        own.iter()
            .filter(|it| !it.is_loopback())
            .filter_map(|it| it.broadcast),
    );
    let own = own.iter().map(|it| it.ip).collect();
    ask(port, wait, &targets, &own, take)
}

fn ask(
    port: u16,
    wait: Duration,
    targets: &HashSet<Ipv4Addr>,
    own: &HashSet<Ipv4Addr>,
    mut take: impl FnMut(String) -> bool,
) -> io::Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    let query = query();
    let mut problem = None;
    let mut sent = false;
    for target in targets {
        match socket.send_to(&query, (*target, port)) {
            // Nothing is learned from the one to this machine.
            Ok(_) => sent |= !target.is_loopback(),
            Err(error) => problem = Some(error),
        }
    }
    let end = Instant::now() + wait;
    let mut found = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        socket.set_read_timeout(Some(left))?;
        let (length, from) = match socket.recv_from(&mut buffer) {
            Ok(got) => got,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break;
            }
            // Windows tells here that nobody listens at one of the targets.
            Err(error) if error.kind() == ErrorKind::ConnectionReset => continue,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if let Some(address) = address(&buffer[..length], from, own)
            && !found.contains(&address)
        {
            found.push(address.clone());
            if !take(address) {
                break;
            }
        }
    }
    match problem {
        Some(error) if found.is_empty() && !sent => Err(error),
        _ => Ok(()),
    }
}

/// Padded with spaces, so that no answer is longer than it.
fn query() -> Vec<u8> {
    let contract: Value = serde_json::from_str(CONTRACT).expect("the contract is JSON");
    let text = contract["discoveryQuery"]
        .as_str()
        .expect("it has the query");
    let length = contract["discoveryQueryBytes"]
        .as_u64()
        .expect("it has the length");
    let mut query = text.as_bytes().to_vec();
    query.resize(length as usize, b' ');
    query
}

fn address(answer: &[u8], from: SocketAddr, own: &HashSet<Ipv4Addr>) -> Option<String> {
    let answer: Value = serde_json::from_slice(answer).ok()?;
    let port = u16::try_from(answer["port"].as_u64()?).ok()?;
    if answer["service"] != "n2n-nexus" || port == 0 {
        return None;
    }
    let IpAddr::V4(from) = from.ip() else {
        return None;
    };
    // One on this machine may listen only at one of its addresses.
    let bound = answer["host"]
        .as_str()
        .and_then(|host| host.parse::<Ipv4Addr>().ok());
    let host = match bound {
        _ if !from.is_loopback() && !own.contains(&from) => from,
        Some(bound) if !bound.is_unspecified() => bound,
        _ => Ipv4Addr::LOCALHOST,
    };
    Some(format!("{host}:{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn asks_as_the_contract_says_and_takes_only_answers_of_a_host() {
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = host.local_addr().unwrap().port();
        let answers = thread::spawn(move || {
            let mut buffer = [0; 1024];
            let (length, from) = host.recv_from(&mut buffer).unwrap();
            for answer in [
                "hello",
                r#"{"service":"other","version":"1","host":"0.0.0.0","port":1}"#,
                r#"{"service":"n2n-nexus","version":"1","host":"0.0.0.0","port":5799}"#,
                r#"{"service":"n2n-nexus","version":"1","host":"0.0.0.0","port":5799}"#,
            ] {
                host.send_to(answer.as_bytes(), from).unwrap();
            }
            buffer[..length].to_vec()
        });
        let here = HashSet::from([Ipv4Addr::LOCALHOST]);
        let mut found = Vec::new();
        let take = |address| {
            found.push(address);
            true
        };
        ask(port, Duration::from_millis(500), &here, &here, take).unwrap();
        assert_eq!(found, ["127.0.0.1:5799"]);
        let query = answers.join().unwrap();
        assert_eq!(query.len(), 512);
        assert!(query.starts_with(b"n2n-nexus/discover "));
    }

    #[test]
    fn an_answer_from_elsewhere_counts_by_where_it_came_from() {
        let from = "192.168.1.7:5688".parse().unwrap();
        let answer = br#"{"service":"n2n-nexus","version":"1","host":"127.0.0.1","port":5799}"#;
        let got = address(answer, from, &HashSet::new());
        assert_eq!(got.as_deref(), Some("192.168.1.7:5799"));
    }
}
