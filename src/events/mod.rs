// SPDX-License-Identifier: GPL-3.0-or-later
//! The server's next scheduled event: when it starts and who signed up, for
//! the bot's activity, a voice channel's name and, optionally, another
//! service. The event is the bot's own daily one, or one of Discord's
//! scheduled events. People sign up by clicking that voice channel, which lets
//! nobody stay: it is a button; with `/register`; or with "Interested" on a
//! Discord event.
mod publish;
mod signups;

use crate::{
    config::{ConfigResult, Environment},
    label::Label,
};
use chrono::{DateTime, Days, NaiveTime, TimeZone};
use chrono_tz::Tz;
use publish::Publisher;
use serenity::all::{
    ChannelId, CommandInteraction, CreateAllowedMentions, CreateCommand, CreateInteractionResponse,
    CreateInteractionResponseMessage, CreateMessage, GuildId, Http, ScheduledEvent,
    ScheduledEventId, ScheduledEventStatus, UserId, UserPagination, VoiceState,
};
use signups::{Clicks, EventKey, Store};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
};

const POLL: Duration = Duration::from_secs(30);
/// The slash command that signs its sender up.
const COMMAND: &str = "register";
const NAME_CHARS: usize = 48;
/// The most of an event's people Discord gives in one answer.
const PAGE: u64 = 100;
const PAGES: usize = 20;

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    /// Started in Discord and not ended yet.
    Running,
    /// Unix seconds.
    Starts(i64),
}

impl When {
    /// A countdown, since these texts are the same in every time zone, in
    /// whole hours (then days): "in 4 h", "in 1 h" down to half an hour,
    /// "in <30 min", "now". Discord allows a channel's name few changes, so
    /// it changes when the hour does and a rename is free for a sign-up.
    fn text(self, now: i64) -> String {
        let Self::Starts(start) = self else {
            return "now".into();
        };
        match (start - now + 59) / 60 {
            ..=0 => "now".into(),
            1..30 => "in <30 min".into(),
            minutes @ 30..2880 => format!("in {} h", (minutes + 30) / 60),
            minutes => format!("in {} d", (minutes + 720) / 1440),
        }
    }
}

/// What is shown of the next event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upcoming {
    when: When,
    signed_up: u64,
}

impl Upcoming {
    #[cfg(test)]
    pub fn starting(start: i64, signed_up: u64) -> Self {
        Self {
            when: When::Starts(start),
            signed_up,
        }
    }

    /// The activity's part: "in 5 h · 12 signed up".
    pub fn label(&self, now: i64) -> String {
        format!("{} · {} signed up", self.when.text(now), self.signed_up)
    }
}

/// The event channel's name: "📅 in 5 h · 12 signed up".
fn channel_name(next: Option<&Upcoming>, now: i64) -> String {
    match next {
        Some(next) => format!("📅 {}", next.label(now)),
        None => "📅 no event planned".into(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Snapshot {
    /// Discord has not been asked yet.
    #[default]
    Pending,
    Listed(Option<Upcoming>),
}
impl Snapshot {
    pub fn upcoming(&self) -> Option<&Upcoming> {
        match self {
            Self::Listed(next) => next.as_ref(),
            Self::Pending => None,
        }
    }
}

/// An event that is scheduled or running.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Listed {
    key: EventKey,
    name: String,
    when: When,
}

/// The running events, then the others by their start (the Unix second given
/// with each).
fn in_order(mut events: Vec<(i64, Listed)>) -> Vec<Listed> {
    events.sort_by_key(|(start, event)| (event.when != When::Running, *start));
    events.into_iter().map(|(_, event)| event).collect()
}

/// The events Discord lists as scheduled or running, each with its start.
fn discord_events(events: Vec<ScheduledEvent>) -> Vec<(i64, Listed)> {
    events
        .into_iter()
        .filter_map(|event| {
            let start = event.start_time.unix_timestamp();
            let when = match event.status {
                ScheduledEventStatus::Active => When::Running,
                ScheduledEventStatus::Scheduled => When::Starts(start),
                _ => return None,
            };
            let event = Listed {
                key: EventKey::Discord(event.id),
                name: name(&event.name),
                when,
            };
            Some((start, event))
        })
        .collect()
}

/// How long the daily event runs. Its sign-ups end with it: the next day's
/// starts with nobody.
const DAILY_LASTS: i64 = 3600;

/// "19:00 Europe/Warsaw": a time of day where its clock is, summer time included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DailyAt {
    at: NaiveTime,
    zone: Tz,
}
impl FromStr for DailyAt {
    type Err = &'static str;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        const EXPECTED: &str = "expected a time and a time zone, as in 19:00 Europe/Warsaw";
        let (at, zone) = raw.split_once(char::is_whitespace).ok_or(EXPECTED)?;
        Ok(Self {
            at: NaiveTime::parse_from_str(at, "%H:%M").map_err(|_| EXPECTED)?,
            zone: zone.trim().parse().map_err(|_| EXPECTED)?,
        })
    }
}

/// The event the bot holds itself, every day.
struct Daily {
    at: DailyAt,
    name: String,
}
impl Daily {
    /// The day's event that has not ended at `now`, with its start: the
    /// running one, else the next.
    fn occurrence(&self, now: i64) -> Option<(i64, Listed)> {
        let DailyAt { at, zone } = self.at;
        let today = DateTime::from_timestamp(now, 0)?
            .with_timezone(&zone)
            .date_naive();
        // Yesterday's can still run past midnight. A day whose clock skips
        // the time (summer time's hour) has none.
        let start = [
            today.pred_opt(),
            Some(today),
            today.checked_add_days(Days::new(1)),
        ]
        .into_iter()
        .flatten()
        .filter_map(|day| {
            Some(
                zone.from_local_datetime(&day.and_time(at))
                    .earliest()?
                    .timestamp(),
            )
        })
        .find(|start| start + DAILY_LASTS > now)?;
        let event = Listed {
            key: EventKey::Daily(start),
            name: self.name.clone(),
            when: if start <= now {
                When::Running
            } else {
                When::Starts(start)
            },
        };
        Some((start, event))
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

/// The next event and the people who pressed "Interested" on it.
struct Current {
    event: Listed,
    interested: BTreeSet<UserId>,
}

/// What a click did.
#[derive(Debug, PartialEq, Eq)]
enum Click {
    NoEvent,
    /// Signed up for it before, either way.
    Already(Listed),
    SignedUp(Listed),
}

#[derive(Default)]
struct Book {
    clicks: Clicks,
    current: Option<Current>,
}
impl Book {
    /// Each person once, whichever way they signed up.
    fn upcoming(&self) -> Option<Upcoming> {
        let current = self.current.as_ref()?;
        let people: BTreeSet<UserId> = current
            .interested
            .iter()
            .copied()
            .chain(self.clicks.of(current.event.key))
            .collect();
        Some(Upcoming {
            when: current.event.when,
            signed_up: people.len() as u64,
        })
    }

    /// A person clicked the event channel or sent `/register`.
    fn click(&mut self, user: UserId) -> Click {
        let Some(current) = &self.current else {
            return Click::NoEvent;
        };
        let event = current.event.clone();
        if !current.interested.contains(&user) && self.clicks.add(event.key, user) {
            Click::SignedUp(event)
        } else {
            Click::Already(event)
        }
    }

    /// Discord's listing; whether clicks of an ended event were forgotten.
    fn list(&mut self, listed: &BTreeSet<EventKey>, current: Option<Current>) -> bool {
        self.current = current;
        self.clicks.keep(listed)
    }
}

async fn interested(
    http: &Http,
    guild: GuildId,
    event: ScheduledEventId,
) -> Result<BTreeSet<UserId>, &'static str> {
    let mut people = BTreeSet::new();
    let mut after = None;
    for _ in 0..PAGES {
        // Ascending by person.
        let page = http
            .get_scheduled_event_users(guild, event, Some(PAGE), after, None)
            .await
            .map_err(|_| "Discord did not list the event's people")?;
        people.extend(page.iter().map(|person| person.user.id));
        let (Some(last), true) = (page.last(), page.len() as u64 == PAGE) else {
            return Ok(people);
        };
        after = Some(UserPagination::After(last.user.id));
    }
    Err("The event has more people than this bot reads")
}

async fn read(
    http: &Http,
    guild: GuildId,
    daily: Option<&Daily>,
    now: i64,
) -> Result<(BTreeSet<EventKey>, Option<Current>), &'static str> {
    let events = http
        .get_scheduled_events(guild, false)
        .await
        .map_err(|_| "Discord did not list the scheduled events")?;
    let mut events = discord_events(events);
    events.extend(daily.and_then(|daily| daily.occurrence(now)));
    let listed = in_order(events);
    let keys = listed.iter().map(|event| event.key).collect();
    let current = match listed.into_iter().next() {
        Some(event) => Some(Current {
            interested: match event.key {
                EventKey::Discord(id) => interested(http, guild, id).await?,
                EventKey::Daily(_) => BTreeSet::new(),
            },
            event,
        }),
        None => None,
    };
    Ok((keys, current))
}

pub struct Config {
    guild: GuildId,
    daily: Option<Daily>,
    channel: Option<ChannelId>,
    state_path: PathBuf,
    publisher: Option<Publisher>,
}
impl Config {
    pub fn parse<F: Fn(&str) -> Option<String>>(
        env: &Environment<F>,
    ) -> ConfigResult<Option<Self>> {
        let publisher = Publisher::parse(env)?;
        let channel = env.optional::<ChannelId>("DISCORD_EVENTS_CHANNEL_ID")?;
        let daily = env
            .optional::<DailyAt>("DISCORD_EVENTS_DAILY_AT")?
            .map(|at| Daily {
                at,
                name: name(&env.value("DISCORD_EVENTS_DAILY_NAME").unwrap_or_default()),
            });
        match env.optional::<GuildId>("DISCORD_EVENTS_GUILD_ID")? {
            Some(guild) => Ok(Some(Self {
                guild,
                daily,
                channel,
                state_path: env
                    .value("DISCORD_EVENTS_STATE_PATH")
                    .unwrap_or_else(|| ".signups.json".into())
                    .into(),
                publisher,
            })),
            None if daily.is_some() || channel.is_some() || publisher.is_some() => {
                Err("The other event settings require DISCORD_EVENTS_GUILD_ID".into())
            }
            None => Ok(None),
        }
    }

    /// The voice channel that shows the event and signs up whoever clicks it.
    pub fn channel(&self) -> Option<ChannelId> {
        self.channel
    }
}

/// What the activity and the event channel would say now, without a gateway
/// connection or the clicks on disk.
pub async fn check(config: &Config, http: &Http) -> Result<String, String> {
    let now = unix_now();
    let (_, current) = read(http, config.guild, config.daily.as_ref(), now).await?;
    let next = Book {
        current,
        ..Book::default()
    }
    .upcoming();
    let activity = next
        .as_ref()
        .map_or("No scheduled events".into(), |next| next.label(now));
    Ok(format!("{activity}\n{}", channel_name(next.as_ref(), now)))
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

pub struct Events {
    guild: GuildId,
    daily: Option<Daily>,
    channel: Option<ChannelId>,
    store: Store,
    publisher: Option<Publisher>,
    book: Mutex<Book>,
    shown: watch::Sender<Snapshot>,
}

impl Events {
    pub fn open(config: Config) -> Result<(Arc<Self>, watch::Receiver<Snapshot>), &'static str> {
        let (store, clicks) = Store::open(config.state_path)?;
        let (shown, receiver) = watch::channel(Snapshot::Pending);
        let events = Self {
            guild: config.guild,
            daily: config.daily,
            channel: config.channel,
            store,
            publisher: config.publisher,
            book: Mutex::new(Book {
                clicks,
                current: None,
            }),
            shown,
        };
        Ok((Arc::new(events), receiver))
    }

    fn show(&self, next: Option<Upcoming>) {
        let snapshot = Snapshot::Listed(next);
        self.shown.send_if_modified(|shown| {
            let changed = *shown != snapshot;
            *shown = snapshot;
            changed
        });
    }

    fn save(&self, book: &Book) {
        if let Err(reason) = self.store.save(&book.clicks) {
            eprintln!("{reason}");
        }
    }

    /// A failed listing keeps the last one.
    async fn poll(&self, http: &Http) -> Result<Option<Upcoming>, &'static str> {
        let (listed, current) = read(http, self.guild, self.daily.as_ref(), unix_now()).await?;
        let mut book = self.book.lock().await;
        if book.list(&listed, current) {
            self.save(&book);
        }
        let next = book.upcoming();
        self.show(next.clone());
        Ok(next)
    }

    async fn sign_up(&self, user: UserId) -> Click {
        let mut book = self.book.lock().await;
        let click = book.click(user);
        if matches!(click, Click::SignedUp(_)) {
            self.save(&book);
            self.show(book.upcoming());
        }
        click
    }

    /// Someone in the event channel: put out at once and, with an event
    /// they had not signed up for, signed up and told so in the channel's chat.
    pub async fn voice_changed(&self, http: &Http, new: &VoiceState) {
        let Some(channel) = self.channel else {
            return;
        };
        if new.guild_id != Some(self.guild)
            || new.channel_id != Some(channel)
            || new.member.as_ref().is_some_and(|member| member.user.bot)
        {
            return;
        }
        if self
            .guild
            .disconnect_member(http, new.user_id)
            .await
            .is_err()
        {
            eprintln!("Cannot put a person out of the event channel; check Move Members");
        }
        let Click::SignedUp(event) = self.sign_up(new.user_id).await else {
            return;
        };
        let message = CreateMessage::new()
            .content(format!(
                "✅ <@{}> signed up for {}",
                new.user_id,
                time_of(&event)
            ))
            .allowed_mentions(CreateAllowedMentions::new().users([new.user_id]));
        if channel.send_message(http, message).await.is_err() {
            eprintln!("Cannot confirm a sign-up in the event channel; check Send Messages");
        }
    }

    /// Adds `/register` to the server, on every connection: only this
    /// command, never the server's others.
    pub async fn connected(&self, http: &Http) {
        let command = CreateCommand::new(COMMAND).description("Sign up for the next event");
        if self.guild.create_command(http, command).await.is_err() {
            eprintln!("Could not add /{COMMAND}; check the server and the app's permissions");
        }
    }

    /// `/register`: its sender is signed up and told so, alone.
    pub async fn command(&self, http: &Http, command: &CommandInteraction) {
        if command.guild_id != Some(self.guild) || command.data.name != COMMAND {
            return;
        }
        let reply = reply(&self.sign_up(command.user.id).await);
        let message = CreateInteractionResponseMessage::new()
            .content(reply)
            .ephemeral(true);
        let response = CreateInteractionResponse::Message(message);
        if command.create_response(http, response).await.is_err() {
            eprintln!("Could not answer /{COMMAND}");
        }
    }

    pub fn start(self: &Arc<Self>, http: Arc<Http>) -> Vec<JoinHandle<()>> {
        let mut tasks = Vec::new();
        if let Some(channel) = self.channel {
            tasks.push(tokio::spawn(relabel(
                http.clone(),
                Label::new(channel),
                self.shown.subscribe(),
            )));
        }
        let events = self.clone();
        tasks.push(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(POLL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut listing = Health::new("Event listing");
            let mut publishing = Health::new("Event publishing");
            loop {
                ticker.tick().await;
                let polled = events.poll(&http).await;
                listing.report(polled.as_ref().map(|_| ()).map_err(|reason| *reason));
                // Every poll, changed or not: the receiver forgets an event
                // it is no longer told of, so a stopped bot leaves nothing.
                if let (Ok(next), Some(publisher)) = (polled, &events.publisher) {
                    publishing.report(publisher.publish(next.as_ref()).await);
                }
            }
        }));
        tasks
    }
}

/// The event and when it is. Discord writes these timestamps in each reader's
/// own time zone.
fn time_of(event: &Listed) -> String {
    match event.when {
        When::Starts(start) => format!("{}: <t:{start}:F> (<t:{start}:R>)", event.name),
        When::Running => format!("{}, on now", event.name),
    }
}

/// What `/register` answers.
fn reply(click: &Click) -> String {
    match click {
        Click::NoEvent => "No event is planned.".into(),
        Click::Already(event) => format!("You are already signed up for {}", time_of(event)),
        Click::SignedUp(event) => format!("✅ You are signed up for {}", time_of(event)),
    }
}

/// The countdown in the name changes with the clock alone.
async fn relabel(http: Arc<Http>, mut label: Label, mut shown: watch::Receiver<Snapshot>) {
    let mut ticker = tokio::time::interval(POLL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = shown.changed() => if result.is_err() { break; },
            _ = ticker.tick() => {},
        }
        let snapshot = shown.borrow().clone();
        if let Snapshot::Listed(next) = snapshot {
            label
                .show(&http, channel_name(next.as_ref(), unix_now()))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: u64, name: &str, start: &str, status: u8) -> ScheduledEvent {
        serde_json::from_value(serde_json::json!({
            "id": id.to_string(),
            "guild_id": "1",
            "name": name,
            "scheduled_start_time": start,
            "privacy_level": 2,
            "status": status,
            "entity_type": 3,
        }))
        .unwrap()
    }

    fn upcoming(when: When, signed_up: u64) -> Upcoming {
        Upcoming { when, signed_up }
    }

    fn user(id: u64) -> UserId {
        UserId::new(id)
    }

    fn discord(id: u64) -> EventKey {
        EventKey::Discord(ScheduledEventId::new(id))
    }

    fn current(id: u64, when: When, interested: &[u64]) -> Option<Current> {
        Some(Current {
            event: Listed {
                key: discord(id),
                name: "Game night".into(),
                when,
            },
            interested: interested.iter().map(|&id| user(id)).collect(),
        })
    }

    #[test]
    fn the_running_event_comes_first_then_the_earliest_and_ended_ones_never() {
        let later = event(1, "Later", "2027-01-03T18:00:00Z", 1);
        let sooner = event(2, "Sooner", "2027-01-02T18:00:00Z", 1);
        let ended = event(3, "Ended", "2027-01-01T18:00:00Z", 3);
        let cancelled = event(4, "Cancelled", "2027-01-01T18:00:00Z", 4);
        let running = event(5, "Running", "2027-01-02T20:00:00Z", 2);
        let names = |events: &[&ScheduledEvent]| {
            in_order(discord_events(events.iter().map(|&e| e.clone()).collect()))
                .into_iter()
                .map(|event| (event.name, event.when))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&[&ended, &cancelled]), []);
        assert_eq!(
            names(&[&later, &ended, &sooner, &running]),
            [
                ("Running".to_owned(), When::Running),
                ("Sooner".to_owned(), When::Starts(1798912800)),
                ("Later".to_owned(), When::Starts(1798999200)),
            ]
        );
    }

    #[test]
    fn the_texts_count_down_by_the_hour_and_say_now_from_the_start_on() {
        let label = |left: i64| upcoming(When::Starts(1000 + left), 12).label(1000);
        assert_eq!(label(4 * 86400 + 3600), "in 4 d · 12 signed up");
        assert_eq!(label(47 * 3600 + 20 * 60), "in 47 h · 12 signed up");
        assert_eq!(label(4 * 3600 + 29 * 60), "in 4 h · 12 signed up");
        assert_eq!(label(3 * 3600 + 30 * 60), "in 4 h · 12 signed up");
        assert_eq!(label(3 * 3600 + 29 * 60), "in 3 h · 12 signed up");
        assert_eq!(label(90 * 60), "in 2 h · 12 signed up");
        assert_eq!(label(89 * 60), "in 1 h · 12 signed up");
        assert_eq!(label(30 * 60 - 1), "in 1 h · 12 signed up");
        assert_eq!(label(29 * 60), "in <30 min · 12 signed up");
        assert_eq!(label(1), "in <30 min · 12 signed up");
        assert_eq!(label(0), "now · 12 signed up");
        assert_eq!(label(-600), "now · 12 signed up");
        assert_eq!(upcoming(When::Running, 0).label(1000), "now · 0 signed up");
        assert_eq!(
            channel_name(Some(&upcoming(When::Starts(3600), 3)), 0),
            "📅 in 1 h · 3 signed up"
        );
        assert_eq!(channel_name(None, 0), "📅 no event planned");
    }

    #[test]
    fn an_event_name_is_one_bounded_line() {
        assert_eq!(name("  Сбор\n2 января\t20:00 "), "Сбор 2 января 20:00");
        assert_eq!(name("\u{7}\n"), "Event");
        assert_eq!(name(&"ab ".repeat(40)).chars().count(), NAME_CHARS - 1);
    }

    #[test]
    fn a_person_counts_once_whether_they_clicked_pressed_interested_or_both() {
        let mut book = Book::default();
        assert_eq!(book.click(user(7)), Click::NoEvent);
        assert_eq!(book.upcoming(), None);

        let both = [discord(1), discord(2)].into();
        book.list(&both, current(1, When::Starts(500), &[7, 8]));
        assert_eq!(book.upcoming(), Some(upcoming(When::Starts(500), 2)));
        assert!(matches!(book.click(user(7)), Click::Already(_)));
        assert!(
            matches!(book.click(user(9)), Click::SignedUp(event) if event.when == When::Starts(500))
        );
        assert!(matches!(book.click(user(9)), Click::Already(_)));
        assert_eq!(book.upcoming().unwrap().signed_up, 3);

        // The clicker presses Interested too, another leaves.
        assert!(!book.list(&both, current(1, When::Running, &[7, 9])));
        assert_eq!(book.upcoming(), Some(upcoming(When::Running, 2)));

        // The event ends: the next one starts with its own people.
        let second = [discord(2)].into();
        assert!(book.list(&second, current(2, When::Starts(900), &[])));
        assert_eq!(book.upcoming().unwrap().signed_up, 0);
        assert!(matches!(book.click(user(9)), Click::SignedUp(_)));
        assert!(book.list(&BTreeSet::new(), None));
        assert_eq!(book.upcoming(), None);
    }

    #[test]
    fn the_answers_give_the_time_in_the_readers_own_zone() {
        let event = |when| Listed {
            key: discord(1),
            name: "Game night".into(),
            when,
        };
        assert_eq!(
            time_of(&event(When::Starts(1798912800))),
            "Game night: <t:1798912800:F> (<t:1798912800:R>)"
        );
        assert_eq!(time_of(&event(When::Running)), "Game night, on now");
        assert_eq!(reply(&Click::NoEvent), "No event is planned.");
        assert_eq!(
            reply(&Click::Already(event(When::Running))),
            "You are already signed up for Game night, on now"
        );
        assert_eq!(
            reply(&Click::SignedUp(event(When::Running))),
            "✅ You are signed up for Game night, on now"
        );
    }

    /// 19:00 in Poland: 18:00 UTC in winter, 17:00 UTC in summer.
    #[test]
    fn the_daily_event_runs_an_hour_at_its_zones_time_then_it_is_the_next_days() {
        let daily = Daily {
            at: "19:00 Europe/Warsaw".parse().unwrap(),
            name: "Game night".into(),
        };
        let utc = |text: &str| DateTime::parse_from_rfc3339(text).unwrap().timestamp();
        let at = |now: &str| {
            let (_, event) = daily.occurrence(utc(now)).unwrap();
            (event.key, event.when)
        };
        let jan2 = utc("2027-01-02T18:00:00Z");
        let jan3 = utc("2027-01-03T18:00:00Z");
        assert_eq!(
            at("2027-01-02T10:00:00Z"),
            (EventKey::Daily(jan2), When::Starts(jan2))
        );
        assert_eq!(
            at("2027-01-02T18:00:00Z"),
            (EventKey::Daily(jan2), When::Running)
        );
        assert_eq!(
            at("2027-01-02T18:59:59Z"),
            (EventKey::Daily(jan2), When::Running)
        );
        assert_eq!(
            at("2027-01-02T19:00:00Z"),
            (EventKey::Daily(jan3), When::Starts(jan3))
        );
        // Past midnight in Poland it is still the same day's until it starts.
        assert_eq!(
            at("2027-01-02T23:30:00Z"),
            (EventKey::Daily(jan3), When::Starts(jan3))
        );
        let july = utc("2027-07-10T17:00:00Z");
        assert_eq!(
            at("2027-07-10T12:00:00Z"),
            (EventKey::Daily(july), When::Starts(july))
        );
        for wrong in [
            "19:00",
            "Europe/Warsaw",
            "25:00 Europe/Warsaw",
            "19:00 Poland/Nowhere",
            "7pm UTC",
        ] {
            assert!(wrong.parse::<DailyAt>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_days_sign_ups_end_with_its_event() {
        let daily = Daily {
            at: "19:00 Europe/Warsaw".parse().unwrap(),
            name: "Game night".into(),
        };
        let start = 1798912800; // 2027-01-02 18:00 UTC
        let list = |book: &mut Book, now: i64| {
            let (_, event) = daily.occurrence(now).unwrap();
            book.list(
                &[event.key].into(),
                Some(Current {
                    event,
                    interested: BTreeSet::new(),
                }),
            )
        };
        let mut book = Book::default();
        list(&mut book, start - 7200);
        assert!(matches!(book.click(user(7)), Click::SignedUp(_)));
        // The same person again, whatever they are called now.
        assert!(matches!(book.click(user(7)), Click::Already(_)));
        assert!(!list(&mut book, start + 1800));
        assert!(matches!(book.click(user(8)), Click::SignedUp(_)));
        assert_eq!(book.upcoming(), Some(upcoming(When::Running, 2)));
        assert!(list(&mut book, start + 3600));
        assert_eq!(
            book.upcoming(),
            Some(upcoming(When::Starts(start + 86400), 0))
        );
        assert!(matches!(book.click(user(7)), Click::SignedUp(_)));
    }

    /// A Discord event at another time stands beside the daily one: the
    /// running one first, else the earlier.
    #[test]
    fn the_daily_event_and_discords_are_one_list() {
        let daily = Daily {
            at: "19:00 Europe/Warsaw".parse().unwrap(),
            name: "Daily".into(),
        };
        let special = event(9, "Special", "2027-01-02T16:00:00Z", 1);
        let first = |now: i64| {
            let mut events = discord_events(vec![special.clone()]);
            events.extend(daily.occurrence(now));
            in_order(events).remove(0).name
        };
        let start = 1798912800;
        assert_eq!(first(start - 5 * 3600), "Special");
        assert_eq!(first(start + 60), "Daily");
    }

    #[test]
    fn the_channel_and_publishing_need_the_event_server() {
        let daily = |guild: Option<&str>| {
            Config::parse(&Environment::new(|key| match key {
                "DISCORD_EVENTS_GUILD_ID" => guild.map(str::to_owned),
                "DISCORD_EVENTS_DAILY_AT" => Some("19:00 Europe/Warsaw".to_owned()),
                _ => None,
            }))
        };
        assert!(daily(Some("5")).unwrap().unwrap().daily.is_some());
        assert!(daily(None).is_err());
        let parse = |guild: Option<&str>, channel: Option<&str>, url: Option<&str>| {
            Config::parse(&Environment::new(|key| match key {
                "DISCORD_EVENTS_GUILD_ID" => guild.map(str::to_owned),
                "DISCORD_EVENTS_CHANNEL_ID" => channel.map(str::to_owned),
                "EVENTS_PUBLISH_URL" => url.map(str::to_owned),
                "EVENTS_PUBLISH_TOKEN" => url.map(|_| "secret".to_owned()),
                _ => None,
            }))
        };
        let url = Some("https://example.com/api/game-night");
        assert!(parse(None, None, None).unwrap().is_none());
        let plain = parse(Some("5"), None, None).unwrap().unwrap();
        assert!(plain.channel().is_none() && plain.publisher.is_none());
        let full = parse(Some("5"), Some("6"), url).unwrap().unwrap();
        assert_eq!(full.channel(), Some(ChannelId::new(6)));
        assert!(full.publisher.is_some());
        assert!(parse(None, Some("6"), None).is_err());
        assert!(parse(None, None, url).is_err());
        assert!(parse(Some("5"), Some("0"), None).is_err());
    }
}
