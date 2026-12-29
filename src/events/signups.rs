// SPDX-License-Identifier: GPL-3.0-or-later
//! Who signed up by clicking the event channel, per event, kept on disk.
//! "Interested" on the event itself is Discord's to keep.
use serde::{Deserialize, Serialize};
use serenity::all::{ScheduledEventId, UserId};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

const VERSION: u8 = 1;

/// Which event people sign up for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKey {
    /// One of Discord's scheduled events.
    Discord(ScheduledEventId),
    /// The daily event's day: the Unix second it starts.
    Daily(i64),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Clicks(BTreeMap<EventKey, BTreeSet<UserId>>);

#[derive(Deserialize, Serialize)]
struct Document {
    version: u8,
    events: Vec<Signed>,
}
#[derive(Deserialize, Serialize)]
struct Signed {
    event: EventKey,
    users: Vec<UserId>,
}

impl Clicks {
    fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        let document: Document =
            serde_json::from_slice(bytes).map_err(|_| "Invalid sign-up state file")?;
        if document.version != VERSION {
            return Err("Unsupported sign-up state file version");
        }
        let mut clicks = BTreeMap::new();
        for signed in document.events {
            let users: BTreeSet<_> = signed.users.iter().copied().collect();
            if users.len() != signed.users.len() || clicks.insert(signed.event, users).is_some() {
                return Err("Sign-up state file repeats an event or a person");
            }
        }
        Ok(Self(clicks))
    }

    fn document(&self) -> Document {
        Document {
            version: VERSION,
            events: self
                .0
                .iter()
                .map(|(&event, users)| Signed {
                    event,
                    users: users.iter().copied().collect(),
                })
                .collect(),
        }
    }

    /// Whether the person had not clicked for the event before.
    pub fn add(&mut self, event: EventKey, user: UserId) -> bool {
        self.0.entry(event).or_default().insert(user)
    }

    pub fn of(&self, event: EventKey) -> impl Iterator<Item = UserId> + '_ {
        self.0.get(&event).into_iter().flatten().copied()
    }

    /// Forgets the events Discord no longer lists; whether there was one.
    pub fn keep(&mut self, listed: &BTreeSet<EventKey>) -> bool {
        let before = self.0.len();
        self.0.retain(|event, _| listed.contains(event));
        self.0.len() != before
    }
}

pub struct Store {
    path: PathBuf,
}
impl Store {
    pub fn open(path: PathBuf) -> Result<(Self, Clicks), &'static str> {
        let clicks = match fs::read(&path) {
            Ok(bytes) => Clicks::parse(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Clicks::default(),
            Err(_) => return Err("Cannot read sign-up state file"),
        };
        let store = Self { path };
        store.save(&clicks)?;
        Ok((store, clicks))
    }

    pub fn save(&self, clicks: &Clicks) -> Result<(), &'static str> {
        let bytes = serde_json::to_vec_pretty(&clicks.document())
            .map_err(|_| "Cannot encode sign-up state")?;
        crate::disk::replace(&self.path, &bytes).map_err(|_| "Cannot persist sign-up state")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: u64) -> EventKey {
        EventKey::Discord(ScheduledEventId::new(id))
    }
    fn user(id: u64) -> UserId {
        UserId::new(id)
    }

    #[test]
    fn a_click_counts_once_per_event_and_ended_events_are_forgotten() {
        let mut clicks = Clicks::default();
        assert!(clicks.add(event(1), user(7)));
        assert!(!clicks.add(event(1), user(7)));
        assert!(clicks.add(event(2), user(7)));
        assert!(clicks.add(event(2), user(8)));
        assert_eq!(clicks.of(event(2)).collect::<Vec<_>>(), [user(7), user(8)]);
        assert_eq!(clicks.of(event(3)).count(), 0);
        assert!(!clicks.keep(&[event(1), event(2), event(3)].into()));
        assert!(clicks.keep(&[event(2)].into()));
        assert_eq!(clicks.of(event(1)).count(), 0);
        assert_eq!(clicks.of(event(2)).count(), 2);
    }

    #[test]
    fn the_file_keeps_the_clicks_and_a_broken_one_stops_startup() {
        let path = std::env::temp_dir().join(format!("signups-{}.json", std::process::id()));
        let _ = fs::remove_file(&path);
        let (store, mut clicks) = Store::open(path.clone()).unwrap();
        assert_eq!(clicks, Clicks::default());
        clicks.add(event(5), user(9));
        clicks.add(event(5), user(3));
        clicks.add(EventKey::Daily(1798912800), user(3));
        store.save(&clicks).unwrap();
        assert_eq!(Store::open(path.clone()).unwrap().1, clicks);
        for broken in [
            "{",
            r#"{"version":2,"events":[]}"#,
            r#"{"version":1,"events":[{"event":{"daily":5},"users":["9","9"]}]}"#,
            r#"{"version":1,"events":[{"event":{"daily":5},"users":[]},{"event":{"daily":5},"users":[]}]}"#,
            r#"{"version":1,"events":[{"event":{"discord":"0"},"users":[]}]}"#,
            r#"{"version":1,"events":[{"event":"5","users":[]}]}"#,
        ] {
            fs::write(&path, broken).unwrap();
            assert!(Store::open(path.clone()).is_err(), "{broken}");
        }
        fs::remove_file(&path).unwrap();
    }
}
