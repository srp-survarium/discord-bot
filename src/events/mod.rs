// SPDX-License-Identifier: GPL-3.0-or-later
//! The server's next scheduled event: when it starts and how many people
//! pressed "Interested", for the bot's activity and, optionally, another
//! service. Discord holds the event and the sign-ups; this only reads them.
mod publish;

use crate::config::{ConfigResult, Environment};
use publish::Publisher;
use serenity::all::{GuildId, Http, ScheduledEvent, ScheduledEventStatus};
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinHandle};

const POLL: Duration = Duration::from_secs(30);
const NAME_CHARS: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    /// Started in Discord and not ended yet.
    Running,
    /// Unix seconds.
    Starts(i64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upcoming {
    name: String,
    when: When,
    signed_up: u64,
}

impl Upcoming {
    /// The running event, else the one that starts first.
    fn next(events: Vec<ScheduledEvent>) -> Result<Option<Self>, &'static str> {
        let mut listed = Vec::new();
        for event in events {
            let start = event.start_time.unix_timestamp();
            let when = match event.status {
                ScheduledEventStatus::Active => When::Running,
                ScheduledEventStatus::Scheduled => When::Starts(start),
                _ => continue,
            };
            let signed_up = event
                .user_count
                .ok_or("Discord listed an event without its sign-up count")?;
            let upcoming = Self {
                name: name(&event.name),
                when,
                signed_up,
            };
            listed.push((when != When::Running, start, upcoming));
        }
        listed.sort_by_key(|(waiting, start, _)| (*waiting, *start));
        Ok(listed.into_iter().next().map(|(_, _, upcoming)| upcoming))
    }

    #[cfg(test)]
    pub fn starting(name: &str, start: i64, signed_up: u64) -> Self {
        Self {
            name: name.into(),
            when: When::Starts(start),
            signed_up,
        }
    }

    /// "Game night in 5 h 20 min · 12 signed up". A countdown, since an
    /// activity is the same text for every time zone.
    pub fn label(&self, now: i64) -> String {
        let when = match self.when {
            When::Starts(start) if start > now => format!("in {}", countdown(start - now)),
            _ => "now".into(),
        };
        format!("{} {when} · {} signed up", self.name, self.signed_up)
    }
}

// The name is a moderator's text: one line, bounded.
fn name(raw: &str) -> String {
    let plain: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = line.chars().take(NAME_CHARS).collect();
    match name.trim_end() {
        "" => "Event".into(),
        name => name.into(),
    }
}

fn countdown(seconds: i64) -> String {
    let minutes = (seconds + 59) / 60;
    match (minutes / 1440, minutes % 1440 / 60, minutes % 60) {
        (0, 0, m) => format!("{m} min"),
        (0, h, 0) => format!("{h} h"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, 0, _) => format!("{d} d"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}

pub struct Config {
    guild: GuildId,
    publisher: Option<Publisher>,
}
impl Config {
    pub fn parse<F: Fn(&str) -> Option<String>>(
        env: &Environment<F>,
    ) -> ConfigResult<Option<Self>> {
        let publisher = Publisher::parse(env)?;
        match env.optional::<GuildId>("DISCORD_EVENTS_GUILD_ID")? {
            Some(guild) => Ok(Some(Self { guild, publisher })),
            None if publisher.is_some() => {
                Err("EVENTS_PUBLISH_URL requires DISCORD_EVENTS_GUILD_ID".into())
            }
            None => Ok(None),
        }
    }
}

async fn fetch(http: &Http, guild: GuildId) -> Result<Option<Upcoming>, &'static str> {
    let events = http
        .get_scheduled_events(guild, true)
        .await
        .map_err(|_| "Discord did not list the scheduled events")?;
    Upcoming::next(events)
}

/// What the activity would say now, without a gateway connection.
pub async fn check(config: &Config, http: &Http, now: i64) -> Result<String, String> {
    Ok(match fetch(http, config.guild).await? {
        Some(upcoming) => upcoming.label(now),
        None => "No scheduled events".into(),
    })
}

/// Says a failure once, and its end once.
struct Health {
    what: &'static str,
    failing: bool,
}
impl Health {
    fn new(what: &'static str) -> Self {
        Self {
            what,
            failing: false,
        }
    }
    fn report(&mut self, result: Result<(), &'static str>) {
        match result {
            Ok(()) if self.failing => eprintln!("{} recovered", self.what),
            Err(reason) if !self.failing => eprintln!("{} failed: {reason}", self.what),
            _ => {}
        }
        self.failing = result.is_err();
    }
}

/// The next event as last read; `None` before the first listing and when
/// nothing is scheduled. A failed listing keeps the last one.
pub fn start(
    config: Config,
    http: Arc<Http>,
) -> (watch::Receiver<Option<Upcoming>>, JoinHandle<()>) {
    let (sender, receiver) = watch::channel(None);
    let task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(POLL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut listing = Health::new("Event listing");
        let mut publishing = Health::new("Event publishing");
        loop {
            ticker.tick().await;
            let next = match fetch(&http, config.guild).await {
                Ok(next) => next,
                Err(reason) => {
                    listing.report(Err(reason));
                    continue;
                }
            };
            listing.report(Ok(()));
            // Every poll, changed or not: the receiver forgets an event it
            // is no longer told of, so a stopped bot leaves nothing behind.
            if let Some(publisher) = &config.publisher {
                publishing.report(publisher.publish(next.as_ref()).await);
            }
            sender.send_if_modified(|current| {
                let changed = *current != next;
                *current = next;
                changed
            });
        }
    });
    (receiver, task)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: u64, name: &str, start: &str, status: u8, users: Option<u64>) -> ScheduledEvent {
        let mut json = serde_json::json!({
            "id": id.to_string(),
            "guild_id": "1",
            "name": name,
            "scheduled_start_time": start,
            "privacy_level": 2,
            "status": status,
            "entity_type": 3,
        });
        if let Some(users) = users {
            json["user_count"] = users.into();
        }
        serde_json::from_value(json).unwrap()
    }

    fn upcoming(when: When, signed_up: u64) -> Upcoming {
        Upcoming {
            name: "Game night".into(),
            when,
            signed_up,
        }
    }

    #[test]
    fn the_running_event_comes_first_then_the_earliest_and_ended_ones_never() {
        let later = event(1, "Later", "2027-01-03T18:00:00Z", 1, Some(4));
        let sooner = event(2, "Sooner", "2027-01-02T18:00:00Z", 1, Some(7));
        let ended = event(3, "Ended", "2027-01-01T18:00:00Z", 3, Some(9));
        let cancelled = event(4, "Cancelled", "2027-01-01T18:00:00Z", 4, Some(9));
        let running = event(5, "Running", "2027-01-02T20:00:00Z", 2, Some(2));
        let next = |events: &[&ScheduledEvent]| {
            Upcoming::next(events.iter().map(|&e| e.clone()).collect())
                .unwrap()
                .map(|u| (u.name, u.when, u.signed_up))
        };
        assert_eq!(next(&[&ended, &cancelled]), None);
        assert_eq!(
            next(&[&later, &ended, &sooner]),
            Some(("Sooner".into(), When::Starts(1798912800), 7))
        );
        assert_eq!(
            next(&[&later, &running, &sooner]),
            Some(("Running".into(), When::Running, 2))
        );
        let uncounted = event(6, "Uncounted", "2027-01-02T18:00:00Z", 1, None);
        assert!(Upcoming::next(vec![uncounted]).is_err());
    }

    #[test]
    fn the_label_counts_down_and_says_now_from_the_start_on() {
        let label = |left: i64| upcoming(When::Starts(1000 + left), 12).label(1000);
        assert_eq!(
            label(3 * 86400 + 4 * 3600 + 60),
            "Game night in 3 d 4 h · 12 signed up"
        );
        assert_eq!(label(2 * 86400), "Game night in 2 d · 12 signed up");
        assert_eq!(
            label(5 * 3600 + 20 * 60),
            "Game night in 5 h 20 min · 12 signed up"
        );
        assert_eq!(label(5 * 3600), "Game night in 5 h · 12 signed up");
        assert_eq!(label(61), "Game night in 2 min · 12 signed up");
        assert_eq!(label(1), "Game night in 1 min · 12 signed up");
        assert_eq!(label(0), "Game night now · 12 signed up");
        assert_eq!(label(-600), "Game night now · 12 signed up");
        assert_eq!(
            upcoming(When::Running, 0).label(1000),
            "Game night now · 0 signed up"
        );
    }

    #[test]
    fn an_event_name_is_one_bounded_line() {
        assert_eq!(name("  Сбор\n2 января\t20:00 "), "Сбор 2 января 20:00");
        assert_eq!(name("\u{7}\n"), "Event");
        assert_eq!(name(&"ab ".repeat(40)).chars().count(), NAME_CHARS - 1);
    }

    #[test]
    fn publishing_needs_the_event_server() {
        let parse = |guild: Option<&str>, url: Option<&str>| {
            Config::parse(&Environment::new(|key| match key {
                "DISCORD_EVENTS_GUILD_ID" => guild.map(str::to_owned),
                "EVENTS_PUBLISH_URL" => url.map(str::to_owned),
                "EVENTS_PUBLISH_TOKEN" => url.map(|_| "secret".to_owned()),
                _ => None,
            }))
        };
        assert!(parse(None, None).unwrap().is_none());
        assert!(parse(Some("5"), None).unwrap().unwrap().publisher.is_none());
        let url = Some("https://example.com/api/game-night");
        assert!(parse(Some("5"), url).unwrap().unwrap().publisher.is_some());
        assert!(parse(None, url).is_err());
    }
}
