// SPDX-License-Identifier: GPL-3.0-or-later
mod channels;
mod config;
mod source;
pub use config::Config;
use serenity::all::Http;
pub use source::{Stats, activity_name};
use std::sync::Arc;
use tokio::{sync::watch, task::JoinHandle};

/// No ambiguous nested options: an initial request, an error, and a valid zero differ.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Snapshot {
    #[default]
    Pending,
    Unavailable,
    Available(Stats),
}
impl Snapshot {
    pub fn stats(self) -> Option<Stats> {
        match self {
            Self::Available(stats) => Some(stats),
            _ => None,
        }
    }
}

/// The counts as last polled, and the channel names kept to them. The
/// activity line is `presence`'s.
pub fn start(config: Config, http: Arc<Http>) -> (watch::Receiver<Snapshot>, Vec<JoinHandle<()>>) {
    let (sender, receiver) = watch::channel(Snapshot::Pending);
    let rename = tokio::spawn(channels::refresh(http, config.targets, receiver.clone()));
    let poll = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(config.interval.duration());
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last = Snapshot::Pending;
        loop {
            ticker.tick().await;
            let snapshot = match config.source.fetch().await {
                Ok(stats) => {
                    if last == Snapshot::Unavailable {
                        eprintln!("Counter source recovered");
                    }
                    Snapshot::Available(stats)
                }
                Err(reason) => {
                    if last != Snapshot::Unavailable {
                        eprintln!("Counter source unavailable: {reason}");
                    }
                    Snapshot::Unavailable
                }
            };
            sender.send_replace(snapshot);
            last = snapshot;
        }
    });
    (receiver, vec![rename, poll])
}
