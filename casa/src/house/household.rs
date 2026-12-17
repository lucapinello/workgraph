//! What the family wrote in `household.toml`, as far as the layer needs it.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::jobs::Change;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Household {
    pub household: Family,
    /// The regular jobs they moved or switched off.
    pub jobs: BTreeMap<String, Change>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Family {
    pub point_of_contact: Option<String>,
    /// Such as "Europe/Rome", when the computer is set to another one.
    pub timezone: Option<String>,
    pub members: Vec<String>,
    pub meal_planning: Meals,
    pub training: Training,
    /// How a household used to move its planning day.
    pub planning: Option<toml::Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Meals {
    plan_weekday_lunches: Option<bool>,
    notes: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Training {
    book_classes: Option<bool>,
    notes: String,
}

impl Household {
    pub fn load(root: &Path) -> Result<Self> {
        match std::fs::read_to_string(root.join("household.toml")) {
            Ok(text) => toml::from_str(&text).context("household.toml has a mistake"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).context("could not read household.toml"),
        }
    }
}

/// The family's clock, if they named one that this computer knows.
pub fn time_zone(root: &Path) -> Option<String> {
    let zone = Household::load(root).ok()?.household.timezone?;
    let known = Path::new("/usr/share/zoneinfo").join(&zone).is_file();
    (known && !zone.starts_with('/')).then_some(zone)
}

impl Meals {
    /// What always holds for the family's meals, one line each.
    pub fn rules(&self) -> Vec<String> {
        let mut rules = lines(&self.notes);
        if self.plan_weekday_lunches == Some(false) && !mentions(&rules, "lunch") {
            rules.push(
                "Nobody is home for lunch from Monday to Friday, so don't plan or buy for those \
                 lunches. Lunches at the weekend, breakfasts and dinners are planned as usual."
                    .into(),
            );
        }
        rules
    }
}

impl Training {
    /// The same for how they train.
    pub fn rules(&self) -> Vec<String> {
        let mut rules = lines(&self.notes);
        if self.book_classes == Some(false) && !mentions(&rules, "class") {
            rules.push(
                "Nobody goes to a class, so plan only what they can do on their own, and never \
                 put a booking on the calendar. This is settled: don't ask about it."
                    .into(),
            );
        }
        rules
    }
}

fn lines(notes: &str) -> Vec<String> {
    let bare = |line: &str| {
        line.trim()
            .trim_start_matches(['-', '*', '•'])
            .trim()
            .to_string()
    };
    notes.lines().map(bare).filter(|l| !l.is_empty()).collect()
}

fn mentions(rules: &[String], word: &str) -> bool {
    rules.iter().any(|r| r.to_lowercase().contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Family {
        toml::from_str::<Household>(text).unwrap().household
    }

    #[test]
    fn their_own_words_come_first_and_a_switch_speaks_only_when_they_said_nothing() {
        let own = read(
            "[household.meal_planning]\nplan_weekday_lunches=false\n\
             notes=\"- No weekday lunches.\\n\\n* No fish two nights running.\"\n\
             [household.training]\nbook_classes=false\nnotes=\"Mobility at home is fine.\"\n",
        );
        let meals = own.meal_planning.rules();
        assert_eq!(
            meals,
            ["No weekday lunches.", "No fish two nights running."]
        );
        let training = own.training.rules();
        assert_eq!(training.len(), 2);
        assert!(training[1].contains("class"), "{training:?}");
    }

    #[test]
    fn a_family_that_said_nothing_has_no_rules() {
        let own = read("[household]\nname='X'\nlanguages=['English']\n");
        assert!(own.meal_planning.rules().is_empty() && own.training.rules().is_empty());
    }
}
