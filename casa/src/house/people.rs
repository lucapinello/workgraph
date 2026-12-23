//! Writing to one person.
//!
//! Some things concern one person and nobody else: a sign-in that only the owner can renew, a
//! question that only they can answer. Those go to that person's own chat, never to the family
//! group.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use worksgood::agency::{
    Agent, TelegramBinding, TelegramBindingMap, is_numeric_id, normalize_identity,
};

use super::House;
use super::household::Household;
use crate::notify::config::NotifyConfig;
use crate::notify::ownership::{Domain, OwnerMap};
use crate::notify::telegram::TelegramChannel;

/// The helper who speaks for the house, by roster name: the one the household names, or else the
/// one who coordinates.
pub fn point_of_contact(house: &House) -> Option<String> {
    let named = Household::load(&house.root)
        .ok()?
        .household
        .point_of_contact;
    let named = named.map(|n| n.trim().to_lowercase());
    named.filter(|n| !n.is_empty()).or_else(|| {
        let roster = OwnerMap::load(&house.root);
        roster
            .owner_for_domain(Domain::Coordination)
            .map(Into::into)
    })
}

/// Whoever is meant by a helper's roster name, a person's name, or an agent id.
pub fn somebody(house: &House, who: &str) -> Result<Agent> {
    let who = who.trim();
    ensure!(!who.is_empty(), "no name was given");
    let sessions = worksgood::chat_sessions::list(&house.wg)?;
    let people = TelegramBindingMap::load(&house.wg.join("agency"))?.bindings;
    let is_called = |name: &String| name.eq_ignore_ascii_case(who);
    let helper = sessions
        .into_iter()
        .find(|(_, s)| s.aliases.iter().any(is_called));
    let id = helper.and_then(|(_, s)| s.agent_id);
    let id = id.or_else(|| {
        people
            .into_iter()
            .find(|p| is_called(&p.name))
            .map(|p| p.agent_id)
    });
    let agents = house.wg.join("agency/cache/agents");
    worksgood::agency::find_agent_by_prefix(&agents, id.as_deref().unwrap_or(who))
        .with_context(|| format!("nobody in this house is called {who:?}"))
}

/// The person who looks after the house: the first one who was confirmed in it.
pub fn owner(house: &House) -> Result<TelegramBinding> {
    let people = TelegramBindingMap::load(&house.wg.join("agency"))?.bindings;
    let first = people.into_iter().next().filter(|p| p.confirmed);
    first.context("nobody has been confirmed as this house's owner")
}

/// The person a task is assigned to. `None` if it is a helper, or someone without Telegram.
pub fn assigned(house: &House, agent: &str) -> Result<Option<TelegramBinding>> {
    let people = TelegramBindingMap::load(&house.wg.join("agency"))?.bindings;
    Ok(people
        .into_iter()
        .find(|p| p.agent_id == agent && p.confirmed))
}

/// Somebody whom the house knows only by their @name has written, so now it knows their number.
///
/// Telegram lets a bot write first only to a number. A name can also change hands, a number cannot.
pub fn learn_number(wg: &Path, number: &str, name: &str) -> Result<()> {
    let agency = wg.join("agency");
    let mut people = TelegramBindingMap::load(&agency)?;
    let name = normalize_identity(name);
    if is_numeric_id(&name) || people.find_by_user(number).is_some() {
        return Ok(());
    }
    let is_theirs = |p: &&mut TelegramBinding| normalize_identity(&p.telegram_user) == name;
    if let Some(person) = people.bindings.iter_mut().find(is_theirs) {
        person.telegram_user = number.into();
        people.save(&agency)?;
    }
    Ok(())
}

/// How the person can respond.
pub enum Answer {
    /// It is only news.
    None,
    /// In their own words. Telegram opens its reply box on the message by itself.
    Words,
    /// With one of these buttons: what it reports, and what it says.
    Buttons(Vec<(String, String)>),
}

/// A message as Telegram wants it.
pub fn message(chat: &str, text: &str, answer: &Answer) -> serde_json::Value {
    let mut body = json!({ "chat_id": chat, "text": text });
    match answer {
        Answer::None => {}
        Answer::Words => body["reply_markup"] = json!({ "force_reply": true }),
        Answer::Buttons(buttons) => {
            let rows = buttons
                .iter()
                .map(|(reports, says)| json!([{ "text": says, "callback_data": reports }]));
            body["reply_markup"] = json!({ "inline_keyboard": rows.collect::<Vec<_>>() });
        }
    }
    body
}

/// Which message went out, so that a reply to it can be recognised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    pub bot: String,
    pub chat: String,
    pub message: String,
}

/// Write to a person in their own chat: from the helper with this id, or else from the bot they know,
/// or else from the point of contact's.
pub fn write_to(
    house: &House,
    person: &TelegramBinding,
    from: Option<&str>,
    text: &str,
    answer: &Answer,
) -> Result<Sent> {
    let chat = private_chat(person)?;
    let config = NotifyConfig::load_from(&house.wg.join("notify.toml"))?;
    let mut bots = TelegramChannel::all_from_notify_config(&config)?;
    let first = point_of_contact(house);
    bots.sort_by_cached_key(|b| {
        let helper = || somebody(house, b.agent_id()?).ok().map(|helper| helper.id);
        let theirs = from.is_some_and(|from| helper().as_deref() == Some(from));
        let known = person.bot_id.as_deref() == Some(b.bot_id());
        (!theirs, !known, b.agent_id() != first.as_deref())
    });

    let body = message(&chat, text, answer);
    let runtime = tokio::runtime::Runtime::new()?;
    let mut last = anyhow::anyhow!("no bot is configured");
    for bot in bots {
        // A bot cannot open a chat with somebody who never wrote to it, so each one gets a try.
        match runtime.block_on(bot.api_call("sendMessage", &body)) {
            Ok(said) => {
                return Ok(Sent {
                    bot: bot.bot_id().into(),
                    chat,
                    message: said["result"]["message_id"].to_string(),
                });
            }
            Err(e) => last = e,
        }
    }
    Err(last.context(format!("could not write to {}", person.name)))
}

pub fn tell_owner(house: &House, text: &str) -> Result<()> {
    write_to(house, &owner(house)?, None, text, &Answer::None).map(drop)
}

/// A group id is negative, and a bot cannot open a chat by @name.
pub fn private_chat(person: &TelegramBinding) -> Result<String> {
    let id = person.telegram_user.trim();
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        bail!("{} has no private chat the house can write to", person.name);
    }
    Ok(id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn house(people: &[(&str, &str, bool)]) -> (tempfile::TempDir, House) {
        let dir = tempfile::tempdir().unwrap();
        let wg = dir.path().join(".wg");
        std::fs::create_dir(&wg).unwrap();
        let mut map = TelegramBindingMap::default();
        for (user, name, confirmed) in people {
            let mut b = TelegramBinding::new(*user, *name, *name, None, chrono::Utc::now());
            b.confirmed = *confirmed;
            map.add(b).unwrap();
        }
        map.save(&wg.join("agency")).unwrap();
        (dir, House::new(&wg).unwrap())
    }

    #[test]
    fn the_owner_is_the_first_person_and_must_be_confirmed() {
        let (_d, h) = house(&[("5550001", "Ada", true), ("5550002", "Ben", true)]);
        assert_eq!(owner(&h).unwrap().name, "Ada");
        let (_d, h) = house(&[("5550001", "Ada", false), ("5550002", "Ben", true)]);
        assert!(owner(&h).is_err(), "not simply the next one");
        let (_d, h) = house(&[]);
        assert!(owner(&h).is_err());
    }

    /// In a list that was made by hand it may stand as Telegram shows it.
    #[test]
    fn a_name_is_the_same_name_however_it_was_written_down() {
        let (_d, h) = house(&[]);
        let agency = h.wg.join("agency");
        let mut map = TelegramBindingMap::default();
        for name in ["@Ada_L", "ben_l"] {
            let mut one = TelegramBinding::new("1", name, name, None, chrono::Utc::now());
            one.telegram_user = name.into();
            map.bindings.push(one);
        }
        map.save(&agency).unwrap();
        learn_number(&h.wg, "5550001", "ada_l").unwrap();
        learn_number(&h.wg, "5550002", "Ben_L").unwrap();
        let now = TelegramBindingMap::load(&agency).unwrap().bindings;
        let now: Vec<_> = now.iter().map(|p| p.telegram_user.as_str()).collect();
        assert_eq!(now, ["5550001", "5550002"]);
    }

    #[test]
    fn only_a_private_chat_will_do() {
        let who = |user: &str| TelegramBinding::new(user, "a", "Ada", None, chrono::Utc::now());
        assert_eq!(private_chat(&who("5550001")).unwrap(), "5550001");
        for not_private in ["-100777", "ada_l", ""] {
            assert!(private_chat(&who(not_private)).is_err(), "{not_private:?}");
        }
    }
}
