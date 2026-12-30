//! Which computer and Android device take the next lane. Every phone that can
//! be used is used before an emulator. A phone on wifi can be connected to
//! several computers, and each computer has only so much room, so taking the
//! best-ranked pair every time could strand another phone or lane.

/// A candidate, best-ranked first.
pub(super) struct Host {
    /// Lanes it can still take.
    pub room: usize,
    /// The same phone has the same key on every host.
    pub phones: Vec<String>,
    pub emulators: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Pick {
    /// Position in the list of hosts.
    pub host: usize,
    pub key: String,
    pub phone: bool,
}

#[derive(Clone)]
struct Free<'a> {
    room: Vec<usize>,
    /// Each phone with the hosts it is connected to.
    phones: Vec<(&'a str, Vec<usize>)>,
    /// How many each host has. They don't move, so any will do.
    emulators: Vec<usize>,
}

impl Free<'_> {
    /// The most phones that `lanes` more lanes can use at once, and then the
    /// most devices. Seating a device may move earlier ones to another host
    /// but never leaves one out, so phones go first and stay.
    fn best(&self, lanes: usize) -> (usize, usize) {
        let emulators =
            self.emulators.iter().enumerate().flat_map(|(host, n)| (0..self.room[host].min(*n)).map(move |_| vec![host]));
        let devices: Vec<Vec<usize>> = self.phones.iter().map(|(_, hosts)| hosts.clone()).chain(emulators).collect();
        let mut seats = vec![Vec::new(); self.room.len()];
        let (mut phones, mut all) = (0, 0);
        for device in 0..devices.len() {
            if all == lanes {
                break;
            }
            if self.seat(device, &devices, &mut seats, &mut vec![false; self.room.len()]) {
                all += 1;
                phones += usize::from(device < self.phones.len());
            }
        }
        (phones, all)
    }

    fn seat(&self, device: usize, devices: &[Vec<usize>], seats: &mut [Vec<usize>], tried: &mut [bool]) -> bool {
        for &host in &devices[device] {
            if std::mem::replace(&mut tried[host], true) {
                continue;
            }
            if seats[host].len() < self.room[host] {
                seats[host].push(device);
                return true;
            }
            for at in 0..seats[host].len() {
                if self.seat(seats[host][at], devices, seats, tried) {
                    seats[host][at] = device;
                    return true;
                }
            }
        }
        false
    }
}

/// The best-ranked host and device that keep as many phones, and then as many
/// lanes, within reach for the rest of the `lanes`.
pub(super) fn next(hosts: &[Host], lanes: usize) -> Option<Pick> {
    let mut phones: Vec<(&str, Vec<usize>)> = Vec::new();
    for (host, h) in hosts.iter().enumerate() {
        for key in &h.phones {
            match phones.iter_mut().find(|(k, _)| k == key) {
                Some((_, on)) => on.push(host),
                None => phones.push((key, vec![host])),
            }
        }
    }
    let free = Free {
        room: hosts.iter().map(|h| h.room).collect(),
        phones,
        emulators: hosts.iter().map(|h| h.emulators.len()).collect(),
    };
    let (most, all) = free.best(lanes);
    let rest = (most.saturating_sub(1), all.checked_sub(1)?);
    for (host, h) in hosts.iter().enumerate().filter(|(_, h)| h.room > 0) {
        let mut left = free.clone();
        left.room[host] -= 1;
        if most == 0 {
            let Some(key) = h.emulators.first() else { continue };
            left.emulators[host] -= 1;
            if left.best(lanes - 1) == rest {
                return Some(Pick { host, key: key.clone(), phone: false });
            }
            continue;
        }
        for key in &h.phones {
            let mut left = left.clone();
            left.phones.retain(|(k, _)| k != key);
            if left.best(lanes - 1) == rest {
                return Some(Pick { host, key: key.clone(), phone: true });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(room: usize, phones: &[&str], emulators: &[&str]) -> Host {
        let own = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect();
        Host { room, phones: own(phones), emulators: own(emulators) }
    }

    /// Fills the lanes one by one, as placement does.
    fn fill(mut hosts: Vec<Host>, lanes: usize) -> Vec<(usize, String)> {
        let mut picks = Vec::new();
        while picks.len() < lanes {
            let Some(p) = next(&hosts, lanes - picks.len()) else { break };
            hosts[p.host].room -= 1;
            if p.phone {
                hosts.iter_mut().for_each(|h| h.phones.retain(|k| *k != p.key));
            } else {
                hosts[p.host].emulators.retain(|k| *k != p.key);
            }
            picks.push((p.host, p.key));
        }
        picks
    }

    fn picks(list: &[(usize, &str)]) -> Vec<(usize, String)> {
        list.iter().map(|(h, k)| (*h, k.to_string())).collect()
    }

    #[test]
    fn one_lane_takes_the_phone_and_the_rest_take_emulators() {
        let hosts = || vec![host(4, &[], &["a", "b"]), host(1, &["phone"], &["c"])];
        assert_eq!(fill(hosts(), 1), picks(&[(1, "phone")]));
        assert_eq!(fill(hosts(), 3), picks(&[(1, "phone"), (0, "a"), (0, "b")]));
        assert_eq!(fill(hosts(), 9).len(), 3, "the phone's host has no room for its emulator");
        assert_eq!(fill(vec![host(2, &[], &["a"])], 1), picks(&[(0, "a")]));
        assert!(fill(vec![host(0, &["phone"], &["a"]), host(2, &[], &[])], 1).is_empty());
    }

    #[test]
    fn every_phone_in_the_pool_goes_before_any_emulator() {
        let hosts = vec![host(3, &["one"], &["a", "b"]), host(3, &["two", "three"], &["c"])];
        let got = fill(hosts, 4);
        assert_eq!(got[..3], picks(&[(0, "one"), (1, "two"), (1, "three")]));
        assert_eq!(got[3], (0, "a".into()));
    }

    #[test]
    fn a_shared_phone_is_one_device_and_goes_where_it_strands_nothing() {
        assert_eq!(fill(vec![host(2, &["wifi"], &[]), host(2, &["wifi"], &[])], 4), picks(&[(0, "wifi")]));
        // Only the first host has the cabled phone, and room for one lane.
        let hosts = || vec![host(1, &["wifi", "cable"], &[]), host(1, &["wifi"], &[])];
        assert_eq!(fill(hosts(), 2), picks(&[(0, "cable"), (1, "wifi")]));
        assert_eq!(fill(hosts(), 1), picks(&[(0, "wifi")]), "one lane keeps to the ranking");
        // The first host has the only emulator, so the phone runs elsewhere.
        let hosts = vec![host(1, &["wifi"], &["a"]), host(1, &["wifi"], &[])];
        assert_eq!(fill(hosts, 2), picks(&[(1, "wifi"), (0, "a")]));
    }

    #[test]
    fn a_chain_of_shared_phones_is_solved() {
        let hosts = vec![host(1, &["x", "y"], &["a"]), host(1, &["y", "z"], &["b"]), host(1, &["z"], &["c"])];
        let got = fill(hosts, 3);
        assert!(got.iter().all(|(_, key)| ["x", "y", "z"].contains(&key.as_str())), "{got:?}");
    }
}
