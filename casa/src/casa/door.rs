//! Who the house listens to on Telegram.
//!
//! Anybody can find a bot and write to it, and anybody can add it to a group of their own. The
//! house listens to its people, and in the family's own group to everybody. A stranger reads one
//! friendly line, and a group that the house doesn't know never hears from it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use toml_edit::{DocumentMut, Item, TableLike};
use worksgood::agency::human_binding::is_affirmative;
use worksgood::agency::{TelegramBinding, TelegramBindingMap};

use crate::engine_ext::BindingLookup;
use crate::house::people::{self, Answer};
use crate::house::{House, read_state, update_state};
use crate::notify::config::NotifyConfig;
use crate::notify::telegram::{TelegramChannel, TelegramConfig};
use crate::notify::telegram_conversation::onboarding_line;
use crate::notify::{IncomingMessage, NotificationChannel};

/// How long the same chat waits before it is told the same thing again. A bot may only send so many
/// messages a minute, and those are for the family.
const AGAIN: Duration = Duration::minutes(10);
/// How many links of the website somebody may try in that time whom the house doesn't know. The
/// family waits while the website is asked about one.
const LINKS: usize = 5;
/// How long the first message may wait for what Telegram says about the family's group.
const LOOKS_FOR: std::time::Duration = std::time::Duration::from_secs(5);

/// The groups that whoever looks after the house was asked about, each with the number it has now
/// (see [`Door::follows`]).
type Asked = BTreeMap<String, String>;
const ASKED: &str = "groups.json";

/// What the buttons under such a question report.
const OURS: &str = "our-group";
const NOT_OURS: &str = "other-group";

pub(crate) struct Door {
    wg: PathBuf,
    /// The settings of the bots and who lives here, as they could last be read.
    bots: TelegramConfig,
    people: TelegramBindingMap,
    /// The group that was named when this was started, if one was.
    named: Option<String>,
    told: Lately,
    links: Lately,
}

impl Door {
    pub(crate) fn new(wg: &Path, bots: &TelegramConfig, named: Option<&str>) -> Self {
        Self {
            wg: wg.into(),
            bots: bots.clone(),
            people: TelegramBindingMap::default(),
            named: named.map(Into::into),
            told: Lately::default(),
            links: Lately::default(),
        }
    }

    /// Whether this comes from a group that isn't the family's.
    pub(crate) fn leads_elsewhere(&mut self, msg: &IncomingMessage) -> bool {
        in_a_group(msg) && !self.is_ours(msg.chat_id.as_deref().unwrap_or_default())
    }

    /// Whether the website is asked about the link they came with.
    pub(crate) fn may_try_a_link(&mut self, msg: &IncomingMessage) -> bool {
        let chat = msg.chat_id.as_deref().unwrap_or_default();
        self.person(msg).is_some() || self.links.has_room(chat, LINKS)
    }

    /// Whether what they wrote may go on. In the family's group everybody may write, in private only
    /// the family, and only the family presses buttons. Who was invited says yes first.
    pub(crate) fn lets_in(&mut self, msg: &IncomingMessage) -> bool {
        let presses = msg.action_id.is_some();
        if in_a_group(msg) && !presses {
            return true;
        }
        let joins = !presses && !has_a_recording(msg) && says_yes(&msg.body);
        self.person(msg).is_some_and(|who| who.confirmed || joins)
    }

    /// What somebody reads who isn't let in. `None`: nothing. In the family's group it would be for
    /// everybody, and a stranger has read it a moment ago.
    pub(crate) fn turns_away(&mut self, msg: &IncomingMessage) -> Option<String> {
        let chat = msg.chat_id.as_deref().filter(|_| !in_a_group(msg))?;
        match self.person(msg) {
            // Every time, until they are in.
            Some(invited) => Some(format!(
                "Hi {}! \u{1f44b} You've been invited to this family. Reply YES and you're in.",
                invited.name
            )),
            // Not even who lives here.
            None => {
                let is_time = self.told.has_room(chat, 1);
                is_time.then(|| onboarding_line(None))
            }
        }
    }

    /// The group has a new number (see [`IncomingMessage::moved_to`]). If it is the family's, the
    /// settings get it too. `None`: it is not.
    pub(crate) fn follows(&mut self, from: &str, to: &str) -> Option<Result<()>> {
        if self.is_ours(from) {
            return Some(set_group(&self.wg, to, Some(from)));
        }
        // It may become the family's with the question that is out, and that has the old number.
        let asked = House::new(&self.wg).ok()?.state(ASKED);
        let is_asked = read_state::<Asked>(&asked).is_ok_and(|asked| asked.contains_key(from));
        is_asked.then(|| {
            update_state(&asked, |asked: &mut Asked| {
                for now in asked.values_mut().filter(|now| *now == from) {
                    *now = to.into();
                }
                asked.insert(to.into(), to.into());
            })
        })
    }

    /// The family's group may have got a new number while nobody was listening, or an older version
    /// was that didn't mind. Telegram keeps such a message for a day, and the number for good.
    pub(crate) async fn catches_up(&mut self, bot: &TelegramChannel) {
        let groups: BTreeSet<_> = self.groups().map(String::from).collect();
        for group in groups.iter().filter(|chat| chat.starts_with('-')) {
            let now = tokio::time::timeout(LOOKS_FOR, bot.new_number(group)).await;
            if let Ok(Some(now)) = now
                && let Some(Err(e)) = self.follows(group, &now)
            {
                eprintln!("[casa] could not keep the group's new number: {e:#}");
            }
        }
    }

    /// Somebody of the family writes in a group that isn't the family's. It may be their new one,
    /// and whoever looks after the house is asked that once.
    pub(crate) fn asks_about(&mut self, msg: &IncomingMessage) {
        let (Some(group), Some(writer)) = (msg.chat_id.clone(), self.person(msg).cloned()) else {
            return;
        };
        if !writer.confirmed || !self.told.has_room(&group, 1) {
            return;
        }
        let (wg, bot, has_one) = (self.wg.clone(), msg.channel.clone(), self.has_a_group());
        // `write_to` waits for Telegram, and nobody else has to.
        std::thread::spawn(move || {
            if let Err(e) = ask(&wg, &group, &bot, &writer, has_one) {
                eprintln!("[casa] could not ask whose group that is: {e:#}");
            }
        });
    }

    /// Whether this is the answer to [`ask`].
    pub(crate) fn was_asked(msg: &IncomingMessage) -> bool {
        chosen(msg).is_some()
    }

    /// What is said to that. `None`: nothing, because it wasn't their question.
    pub(crate) fn decides(&mut self, msg: &IncomingMessage) -> Option<String> {
        let (group, ours) = chosen(msg)?;
        self.decide(group, ours, msg).unwrap_or_else(|e| {
            eprintln!("[casa] could not change the family's group: {e:#}");
            Some("I couldn't change that. You can choose the group on the settings page.".into())
        })
    }

    fn decide(&mut self, group: &str, ours: bool, by: &IncomingMessage) -> Result<Option<String>> {
        let house = House::new(&self.wg)?;
        let is_owner = |owner: TelegramBinding| by.sender_id == Some(owner.telegram_user);
        if !people::owner(&house).is_ok_and(is_owner) {
            return Ok(None);
        }
        let asked: Asked = read_state(&house.state(ASKED))?;
        let Some(now) = asked.get(group).cloned() else {
            return Ok(Some("That one is already settled, thank you.".into()));
        };
        let there = if in_a_group(by) { "here" } else { "there" };
        if !ours {
            return Ok(Some(format!("All right, I'll stay quiet {there}.")));
        }
        self.look_again();
        let before: Vec<_> = self.groups().map(Into::into).collect();
        set_group(&self.wg, &now, None)?;
        self.named = None;
        // Nobody has to be asked about the group they have just left.
        update_state(&house.state(ASKED), |asked: &mut Asked| {
            asked.retain(|_, number| *number != now);
            asked.extend(before.into_iter().map(|old: String| (old.clone(), old)));
        })?;
        let said = format!("Good, that's our group from now on. I'm listening {there}.");
        Ok(Some(said))
    }

    fn is_ours(&mut self, group: &str) -> bool {
        self.look_again();
        self.groups().any(|ours| ours == group)
    }

    /// The group may have been chosen a minute ago, on the website or with a button.
    fn look_again(&mut self) {
        let now = NotifyConfig::load(self.wg.parent()).ok().flatten();
        if let Some(Ok(bots)) = now.map(|all| TelegramConfig::from_notify_config(&all)) {
            self.bots = bots;
        }
    }

    /// Who wrote this, if the house knows them. They may not have joined yet.
    fn person(&mut self, msg: &IncomingMessage) -> Option<&TelegramBinding> {
        if let Ok(people) = TelegramBindingMap::load(&self.wg.join("agency")) {
            self.people = people;
        }
        self.people
            .find_by_identity(msg.sender_id.as_deref(), Some(&msg.sender))
    }

    fn has_a_group(&self) -> bool {
        self.groups().next().is_some()
    }

    fn groups(&self) -> impl Iterator<Item = &str> {
        let bots = self.bots.bots.values().map(|bot| &bot.chat_id);
        bots.chain([&self.bots.chat_id])
            .chain(&self.named)
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
    }
}

/// When something was last done for each chat, for as long as it counts.
#[derive(Default)]
struct Lately(HashMap<String, Vec<DateTime<Utc>>>);

impl Lately {
    /// Whether this chat gets it once more, with so many in ten minutes. If so, that is counted.
    fn has_room(&mut self, chat: &str, times: usize) -> bool {
        let now = Utc::now();
        self.0.retain(|_, at| {
            at.retain(|at| now - *at < AGAIN);
            !at.is_empty()
        });
        let at = self.0.entry(chat.into()).or_default();
        let has_room = at.len() < times;
        if has_room {
            at.push(now);
        }
        has_room
    }
}

/// A yes to an invitation or to a new home: that word, with whatever stands around it. WG takes
/// nothing else for one, so that nobody joins by mistake.
pub(crate) fn says_yes(text: &str) -> bool {
    is_affirmative(text.trim_matches(|c: char| !c.is_alphabetic()))
}

fn in_a_group(msg: &IncomingMessage) -> bool {
    !matches!(msg.chat_type.as_deref(), Some("private") | None)
}

/// A voice message or a photo is about something, also with a "yes" written under it.
fn has_a_recording(msg: &IncomingMessage) -> bool {
    msg.voice_file_id.is_some() || msg.photo_file_id.is_some()
}

/// The group that somebody was asked about with this button, and whether it says yes.
fn chosen(msg: &IncomingMessage) -> Option<(&str, bool)> {
    match msg.action_id.as_deref()?.split_once(':')? {
        (OURS, group) => Some((group, true)),
        (NOT_OURS, group) => Some((group, false)),
        _ => None,
    }
}

/// Ask whoever looks after the house, in private or, where no bot can write to them, in the group
/// itself. Only their answer counts there too.
fn ask(
    wg: &Path,
    group: &str,
    heard_by: &str,
    writer: &TelegramBinding,
    has_one: bool,
) -> Result<()> {
    let house = House::new(wg)?;
    let asked = house.state(ASKED);
    let is_new = |asked: &mut Asked| asked.insert(group.into(), group.into()).is_none();
    if !update_state(&asked, is_new)? {
        return Ok(());
    }
    let sent = (|| {
        let owner = people::owner(&house)?;
        let bots = NotifyConfig::load(wg.parent())?.context("there are no settings")?;
        let bots = TelegramChannel::all_from_notify_config(&bots)?;
        let bot = bots.iter().find(|bot| bot.channel_type() == heard_by);
        let bot = bot.context("the bot that heard it is gone")?;
        let runtime = tokio::runtime::Runtime::new()?;
        let call = |method: &str, body| runtime.block_on(bot.api_call(method, &body));
        let about = call("getChat", json!({ "chat_id": group }))?;
        let title = about["result"]["title"]
            .as_str()
            .unwrap_or("without a name");
        let title: String = title.chars().take(60).collect();
        let who = if owner.agent_id == writer.agent_id {
            "You"
        } else {
            &writer.name
        };
        let text = format!(
            "{who} just wrote in the group \u{201c}{title}\u{201d}. I don't know it, so I'm quiet there. {}",
            if has_one {
                "Is it the family's new group? If you say yes, I leave the old one and listen there."
            } else {
                "Is it your family's group? If you say yes, we answer there."
            }
        );
        let buttons = |no: &str| {
            let yes = (format!("{OURS}:{group}"), "Yes, that's our group".into());
            Answer::Buttons(vec![yes, (format!("{NOT_OURS}:{group}"), no.into())])
        };
        let no = "No, stay quiet there";
        let Err(e) = people::write_to(&house, &owner, None, &text, &buttons(no)) else {
            return Ok(());
        };
        eprintln!("[casa] asking in the group itself whose it is: {e:#}");
        let text = format!(
            "{}, is this {} If you say yes, {}",
            owner.name,
            if has_one {
                "the family's new group?"
            } else {
                "our family's group?"
            },
            if has_one {
                "I leave the old one and listen here."
            } else {
                "we answer here."
            },
        );
        let body = people::message(group, &text, &buttons("No, stay quiet here"));
        call("sendMessage", body).map(drop)
    })();
    if sent.is_err() {
        update_state(&asked, |asked: &mut Asked| asked.remove(group))?;
    }
    sent
}

/// Give the bots this group, all of them or those that had the one `instead_of` it. Everything else
/// in their settings stays as it is.
fn set_group(wg: &Path, group: &str, instead_of: Option<&str>) -> Result<()> {
    let file = NotifyConfig::file(wg.parent()).context("there are no settings of the bots")?;
    let text = std::fs::read_to_string(&file).context("the settings of the bots")?;
    let mut settings: DocumentMut = text.parse()?;
    let set = |of: &mut dyn TableLike| match of.get_mut("chat_id").and_then(Item::as_value_mut) {
        Some(now) if instead_of.is_none_or(|old| now.as_str().map(str::trim) == Some(old)) => {
            // With the spaces and the remark that stand beside it.
            let beside = now.decor().clone();
            *now = group.into();
            *now.decor_mut() = beside;
        }
        None if instead_of.is_none() => {
            of.insert("chat_id", toml_edit::value(group));
        }
        _ => {}
    };
    let telegram = settings
        .get_mut("telegram")
        .and_then(Item::as_table_like_mut)
        .context("there are no bots in the settings")?;
    if telegram.contains_key("chat_id") {
        set(telegram);
    }
    let bots = telegram.get_mut("bots").and_then(Item::as_table_like_mut);
    for (_, bot) in bots.into_iter().flat_map(|bots| bots.iter_mut()) {
        if let Some(bot) = bot.as_table_like_mut() {
            set(bot);
        }
    }
    worksgood::atomic_file::write_atomic(&file, settings.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::telegram::decode_update;

    const SETTINGS: &str = r#"# Written by the setup page.
[telegram.bots.ada]
bot_token = "111:made-up"
chat_id   = "-1009"  # the family
agent_id  = "ada"

[telegram.bots.ben]
bot_token = "222:made-up"
agent_id  = "ben"
"#;

    /// A house in which Sam lives, and which Kim was invited to.
    fn house(settings: &str) -> (tempfile::TempDir, Door) {
        let dir = tempfile::tempdir().unwrap();
        let wg = dir.path().join(".wg");
        std::fs::create_dir(&wg).unwrap();
        std::fs::write(wg.join("notify.toml"), settings).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let only_ours = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(wg.join("notify.toml"), only_ours).unwrap();
        }
        let mut people = TelegramBindingMap::default();
        for (number, name, joined) in [("5550001", "Sam", true), ("5550009", "Kim", false)] {
            let mut person = TelegramBinding::new(number, name, name, None, Utc::now());
            person.confirmed = joined;
            people.add(person).unwrap();
        }
        people.save(&wg.join("agency")).unwrap();
        let door = Door::new(&wg, &TelegramConfig::default(), None);
        (dir, door)
    }

    fn writes(who: i64, chat: i64, text: &str) -> IncomingMessage {
        let kind = if chat < 0 { "group" } else { "private" };
        let message = json!({
            "message_id": 1, "date": 1, "text": text,
            "from": { "id": who, "is_bot": false }, "chat": { "id": chat, "type": kind },
        });
        decode_update(
            &json!({ "update_id": 1, "message": message }),
            "telegram:ada",
        )
        .unwrap()
    }

    fn presses(who: i64, button: &str) -> IncomingMessage {
        presses_in(who, who, button)
    }

    fn presses_in(chat: i64, who: i64, button: &str) -> IncomingMessage {
        let kind = if chat < 0 { "group" } else { "private" };
        let tap = json!({
            "id": "1", "data": button, "from": { "id": who, "is_bot": false },
            "message": { "message_id": 2, "date": 1, "chat": { "id": chat, "type": kind } },
        });
        decode_update(
            &json!({ "update_id": 1, "callback_query": tap }),
            "telegram:ada",
        )
        .unwrap()
    }

    #[test]
    fn in_private_only_the_family_gets_past_the_door() {
        let (_dir, mut door) = house(SETTINGS);
        assert!(door.lets_in(&writes(5550001, 5550001, "/week")));
        for stranger in ["/week", "/reminders", "YES", "add milk to the list"] {
            assert!(
                !door.lets_in(&writes(666, 666, stranger)),
                "a stranger: {stranger}"
            );
        }
        assert!(!door.lets_in(&presses(666, "done:some-task")));
        let mut other = [(); 3].map(|()| writes(666, 666, "yes"));
        other[0].reply_to = Some(crate::notify::MessageId("1".into()));
        other[1].voice_file_id = Some("1".into());
        other[2].photo_file_id = Some("1".into());
        assert_eq!(other.map(|msg| door.lets_in(&msg)), [false; 3]);

        let line = door.turns_away(&writes(666, 666, "/week")).unwrap();
        assert!(line.contains("I don't recognise you yet") && !line.contains("Sam"));
        assert_eq!(
            door.turns_away(&writes(666, 666, "/week")),
            None,
            "only once"
        );
        assert!(
            door.turns_away(&writes(667, 667, "hi")).is_some(),
            "that is somebody else"
        );
        door.told.0.get_mut("666").unwrap()[0] -= AGAIN;
        let mut later = || door.turns_away(&writes(666, 666, "hello?")).is_some();
        assert_eq!([later(), later()], [true, false], "ten minutes later");
    }

    #[test]
    fn who_was_invited_joins_with_a_yes_and_with_nothing_else() {
        let (_dir, mut door) = house(SETTINGS);
        assert!(!door.lets_in(&writes(5550009, 5550009, "/week")));
        assert!(!door.lets_in(&presses(5550009, "yes")));
        for words in ["/start", "yes please, who are you?", "what?"] {
            let msg = writes(5550009, 5550009, words);
            assert!(!door.lets_in(&msg), "{words}");
            let line = door.turns_away(&msg).expect("every time");
            assert!(line.contains("Hi Kim! \u{1f44b} You've been invited"));
        }
        for yes in ["yes", "Yes!", "YES. \u{1f60a}", " y "] {
            let mut msg = writes(5550009, 5550009, yes);
            assert!(door.lets_in(&msg), "{yes}");
            msg.voice_file_id = Some("1".into());
            assert!(
                !door.lets_in(&msg),
                "they say something else than they write"
            );
        }
    }

    #[test]
    fn a_guest_presses_no_buttons_in_the_familys_group() {
        let (_dir, mut door) = house(SETTINGS);
        assert!(door.lets_in(&presses_in(-1009, 5550001, "done:some-task")));
        for guest in [666, 5550009] {
            let msg = presses_in(-1009, guest, "done:some-task");
            assert!(!door.lets_in(&msg));
            assert_eq!(door.turns_away(&msg), None, "everybody would read it");
        }
    }

    #[test]
    fn who_lives_here_is_known_while_somebody_writes_the_list() {
        let (dir, mut door) = house(SETTINGS);
        let week = writes(5550001, 5550001, "/week");
        assert!(door.lets_in(&week));
        let list = dir.path().join(".wg/agency/bindings/telegram.yaml");
        let whole = std::fs::read_to_string(&list).unwrap();
        std::fs::write(&list, format!("{whole}- telegram_user: [\n")).unwrap();
        assert!(door.lets_in(&week));
        std::fs::write(&list, whole.replace("5550001", "5550002")).unwrap();
        assert!(!door.lets_in(&week), "and whoever has left is out at once");
    }

    #[test]
    fn only_the_family_tries_links_without_end() {
        let (_dir, mut door) = house(SETTINGS);
        let mut may_try = |who| door.may_try_a_link(&writes(who, who, "/start login_guess"));
        assert!((0..LINKS).all(|_| may_try(666)));
        assert!(!may_try(666));
        assert!(may_try(667));
        assert!((0..3 * LINKS).all(|_| may_try(5550001) && may_try(5550009)));
    }

    #[test]
    fn only_the_familys_own_group_is_heard() {
        let (dir, mut door) = house(SETTINGS);
        assert!(!door.leads_elsewhere(&writes(666, -1009, "hello")));
        assert!(
            door.lets_in(&writes(666, -1009, "hello")),
            "a guest may write in there"
        );
        assert!(door.leads_elsewhere(&writes(5550001, -1008, "hello")));
        assert!(!door.leads_elsewhere(&writes(666, 666, "hello")));

        let settings = SETTINGS.replace("-1009", "-1008");
        std::fs::write(dir.path().join(".wg/notify.toml"), settings).unwrap();
        assert!(
            !door.leads_elsewhere(&writes(5550001, -1008, "hello")),
            "chosen on the website a moment ago"
        );
        std::fs::write(dir.path().join(".wg/notify.toml"), "half a fi").unwrap();
        assert!(
            !door.leads_elsewhere(&writes(5550001, -1008, "hello")),
            "somebody is just writing the file"
        );
    }

    #[test]
    fn a_group_with_a_new_number_stays_the_familys() {
        let (dir, mut door) = house(SETTINGS);
        assert!(door.follows("-1008", "-100777").is_none(), "not our group");
        door.follows("-1009", "-100777").unwrap().unwrap();
        let settings = std::fs::read_to_string(dir.path().join(".wg/notify.toml")).unwrap();
        assert_eq!(
            settings,
            SETTINGS.replace("-1009", "-100777"),
            "and nothing else"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = std::fs::metadata(dir.path().join(".wg/notify.toml")).unwrap();
            let rights = file.permissions().mode() & 0o777;
            assert_eq!(rights, 0o600, "the bots' secrets are in there");
        }
        assert!(!door.leads_elsewhere(&writes(5550001, -100777, "hello")));

        let mut moved = json!({
            "message_id": 1, "date": 1, "from": { "id": 5550001, "is_bot": false },
            "chat": { "id": -1009, "type": "group" }, "migrate_to_chat_id": -100777,
        });
        let numbers = |message: &serde_json::Value| {
            let update = json!({ "update_id": 1, "message": message });
            let msg = decode_update(&update, "telegram:ada").unwrap();
            (msg.chat_id.unwrap(), msg.moved_to.unwrap())
        };
        let (from, to) = numbers(&moved);
        assert_eq!((from.as_str(), to.as_str()), ("-1009", "-100777"));
        moved["chat"] = json!({ "id": -100777, "type": "supergroup" });
        moved["migrate_from_chat_id"] = json!(-1009);
        moved.as_object_mut().unwrap().remove("migrate_to_chat_id");
        assert_eq!(
            numbers(&moved),
            (from, to),
            "the new group tells the same story"
        );
    }

    #[test]
    fn only_whoever_looks_after_the_house_chooses_the_group() {
        let (dir, mut door) = house(SETTINGS);
        let yes = format!("{OURS}:-1008");
        let settled = Some("That one is already settled, thank you.".to_string());
        assert_eq!(
            door.decides(&presses(5550001, &yes)),
            settled,
            "nobody was asked"
        );
        let file = dir.path().join(".wg/casa").join(ASKED);
        update_state(&file, |asked: &mut Asked| {
            asked.insert("-1008".into(), "-1008".into());
        })
        .unwrap();
        assert_eq!(
            door.decides(&presses(5550009, &yes)),
            None,
            "Kim wasn't asked"
        );
        assert!(Door::was_asked(&presses(5550001, &yes)));
        assert!(!Door::was_asked(&presses(5550001, "some-task#yes")));
        assert!(!Door::was_asked(&presses(5550001, "done:some-task")));

        let no = door.decides(&presses(5550001, &format!("{NOT_OURS}:-1008")));
        assert_eq!(no.unwrap(), "All right, I'll stay quiet there.");
        assert!(door.leads_elsewhere(&writes(5550001, -1008, "hello")));

        let said = door.decides(&presses(5550001, &yes)).unwrap();
        assert!(said.starts_with("Good, that's our group"), "{said}");
        assert!(!door.leads_elsewhere(&writes(5550001, -1008, "hello")));
        assert!(door.leads_elsewhere(&writes(5550001, -1009, "hello")));
        let settings = std::fs::read_to_string(dir.path().join(".wg/notify.toml")).unwrap();
        assert_eq!(settings.matches("\"-1008\"").count(), 2, "{settings}");
        assert!(settings.contains("# the family"), "{settings}");
        assert_eq!(door.decides(&presses(5550001, &yes)), settled, "once");
        let asked: Asked = read_state(&file).unwrap();
        assert_eq!(asked.into_keys().collect::<Vec<_>>(), ["-1009"]);
    }
}
