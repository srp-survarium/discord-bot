// SPDX-License-Identifier: GPL-3.0-or-later
//! A voice channel whose name is a line of text, renamed as rarely as
//! Discord's limit on channel renames asks.
use serenity::all::{ChannelId, ChannelType, EditChannel, Http};
use std::time::{Duration, Instant};

const RENAME_INTERVAL: Duration = Duration::from_secs(300);
#[derive(Default)]
enum RenameState {
    #[default]
    Fresh,
    Attempted {
        at: Instant,
        published: Option<String>,
    },
}
impl RenameState {
    fn begin(&mut self, name: &str, now: Instant) -> bool {
        let published = match self {
            Self::Fresh => None,
            Self::Attempted { at, published } => {
                if published.as_deref() == Some(name) || now.duration_since(*at) < RENAME_INTERVAL {
                    return false;
                }
                published.take()
            }
        };
        *self = Self::Attempted { at: now, published };
        true
    }
    fn succeeded(&mut self, name: String) {
        if let Self::Attempted { published, .. } = self {
            *published = Some(name);
        }
    }
}

pub struct Label {
    id: ChannelId,
    state: RenameState,
}
impl Label {
    pub fn new(id: ChannelId) -> Self {
        Self {
            id,
            state: RenameState::default(),
        }
    }

    /// Call again with the same name: a refused or too early rename is made later.
    pub async fn show(&mut self, http: &Http, name: String) {
        if !self.state.begin(&name, Instant::now()) {
            return;
        }
        let result = async {
            let channel = self
                .id
                .to_channel(http)
                .await
                .map_err(|_| "Cannot read label channel")?
                .guild()
                .ok_or("A label must be a server voice channel")?;
            if channel.kind != ChannelType::Voice {
                return Err("A label must be a voice channel");
            }
            if channel.name != name {
                self.id
                    .edit(http, EditChannel::new().name(&name))
                    .await
                    .map_err(|_| "Cannot rename label; check channel permissions")?;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => self.state.succeeded(name),
            Err(reason) => eprintln!("{reason}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_renames_retry_after_cooldown_successful_names_are_deduplicated() {
        let now = Instant::now();
        let mut state = RenameState::default();
        assert!(state.begin("Online: 10", now));
        assert!(!state.begin("Online: 10", now + Duration::from_secs(60)));
        assert!(state.begin("Online: 10", now + RENAME_INTERVAL));
        state.succeeded("Online: 10".into());
        assert!(!state.begin("Online: 10", now + RENAME_INTERVAL * 2));
        assert!(state.begin("Online: 12", now + RENAME_INTERVAL * 2));
        assert!(!state.begin("unavailable", now + RENAME_INTERVAL * 2));
        assert!(state.begin("unavailable", now + RENAME_INTERVAL * 3));
    }
}
