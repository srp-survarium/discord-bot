// SPDX-License-Identifier: GPL-3.0-or-later
//! The bot's activity line, and its only writer: the next event, then the
//! server counts, each when its feature is on.
use crate::{counters, events};
use serenity::all::{ActivityData, Context, OnlineStatus};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{sync::watch, task::JoinHandle};

/// Discord's limit for an activity name.
const NAME_CHARS: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Shown {
    text: Option<String>,
    status: OnlineStatus,
}

/// `counters` is `None` with the feature off; counts not read yet show nothing.
fn shown(
    counters: Option<counters::Snapshot>,
    event: Option<&events::Upcoming>,
    now: i64,
) -> Shown {
    let counts = match counters {
        None | Some(counters::Snapshot::Pending) => None,
        Some(snapshot) => Some(counters::activity_name(snapshot.stats())),
    };
    let parts: Vec<String> = event
        .map(|event| event.label(now))
        .into_iter()
        .chain(counts)
        .collect();
    Shown {
        text: (!parts.is_empty()).then(|| parts.join(" · ").chars().take(NAME_CHARS).collect()),
        status: if counters == Some(counters::Snapshot::Unavailable) {
            OnlineStatus::Idle
        } else {
            OnlineStatus::Online
        },
    }
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

async fn changed<T>(receiver: &mut Option<watch::Receiver<T>>) {
    if let Some(receiver) = receiver
        && receiver.changed().await.is_ok()
    {
        return;
    }
    std::future::pending().await
}

pub fn start(
    mut gateway: watch::Receiver<Option<Context>>,
    mut counters: Option<watch::Receiver<counters::Snapshot>>,
    mut events: Option<watch::Receiver<Option<events::Upcoming>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // An event's countdown changes with the clock alone.
        let mut minute = tokio::time::interval(Duration::from_secs(60));
        minute.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut published = None;
        loop {
            let reconnected = tokio::select! {
                result = gateway.changed() => { if result.is_err() { break; } true },
                () = changed(&mut counters) => false,
                () = changed(&mut events) => false,
                _ = minute.tick() => false,
            };
            let Some(ctx) = gateway.borrow().clone() else {
                continue;
            };
            let event = events.as_ref().and_then(|events| events.borrow().clone());
            let counts = counters.as_ref().map(|counters| *counters.borrow());
            let shown = shown(counts, event.as_ref(), unix_now());
            if reconnected || published.as_ref() != Some(&shown) {
                ctx.set_presence(shown.text.clone().map(ActivityData::watching), shown.status);
                published = Some(shown);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use counters::{Snapshot, Stats};

    const STATS: Stats = Stats {
        online: 9,
        registered: Some(72),
        matches: Some(2),
        queued: Some(1),
    };

    #[test]
    fn counts_alone_show_as_before_and_a_failed_source_is_idle() {
        let text = |snapshot| shown(Some(snapshot), None, 0);
        assert_eq!(
            text(Snapshot::Available(STATS)),
            Shown {
                text: Some("9 online · 2 matches · 1 queued".into()),
                status: OnlineStatus::Online
            }
        );
        assert_eq!(
            text(Snapshot::Unavailable),
            Shown {
                text: Some("Server stats unavailable".into()),
                status: OnlineStatus::Idle
            }
        );
        assert_eq!(text(Snapshot::Pending).text, None);
        assert_eq!(shown(None, None, 0).text, None);
        let zero = Stats { online: 0, ..STATS };
        assert_ne!(text(Snapshot::Available(zero)), text(Snapshot::Unavailable));
        let queued = Stats {
            queued: Some(2),
            ..STATS
        };
        assert_ne!(
            text(Snapshot::Available(queued)),
            text(Snapshot::Available(STATS))
        );
    }

    #[test]
    fn the_next_event_leads_and_stands_without_counts() {
        let event = events::Upcoming::starting("Game night", 3600, 12);
        assert_eq!(
            shown(Some(Snapshot::Available(STATS)), Some(&event), 0)
                .text
                .unwrap(),
            "Game night in 1 h · 12 signed up · 9 online · 2 matches · 1 queued"
        );
        for counts in [None, Some(Snapshot::Pending)] {
            assert_eq!(
                shown(counts, Some(&event), 3600).text.unwrap(),
                "Game night now · 12 signed up"
            );
        }
        let long = events::Upcoming::starting(&"я".repeat(200), 0, 1);
        assert_eq!(
            shown(None, Some(&long), 0).text.unwrap().chars().count(),
            NAME_CHARS
        );
    }
}
