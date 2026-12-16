//! What the instructions of a regular job can refer to: `{{next_week}}`, or the name of whoever
//! cooks. They are written once for every house, so they cannot name anybody themselves.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{Datelike, Days, NaiveDate};

use super::household::Household;
use super::{House, people};
use crate::notify::ownership::{Domain, OwnerMap};

const HELPERS: [Domain; 6] = [
    Domain::MealPlanning,
    Domain::Cooking,
    Domain::Workouts,
    Domain::Calendar,
    Domain::Shopping,
    Domain::Coordination,
];

const FACTS: [&str; 8] = [
    "casa",
    "next_week",
    "next_monday",
    "next_sunday",
    "family",
    "owner",
    "meal_rules",
    "training_rules",
];

pub struct Wording(BTreeMap<&'static str, String>);

impl Wording {
    /// For a run on `day`. `code` is where Casa's own files are.
    pub fn new(house: &House, code: &Path, day: NaiveDate) -> Result<Self> {
        let family = Household::load(&house.root)?.household;
        let names = OwnerMap::load(&house.root);
        let called = |id: String| {
            let mut all = names.display_names();
            let name = all.find(|(of, _)| *of == id).map(|(_, name)| name.into());
            name.unwrap_or(id)
        };
        let mut facts: BTreeMap<_, _> = HELPERS
            .iter()
            .filter_map(|d| Some((d.slug(), called(helper(house, *d)?))))
            .collect();

        let monday = day - Days::new(day.weekday().num_days_from_monday().into()) + Days::new(7);
        let sunday = monday + Days::new(6);
        let week = monday.iso_week();
        let owner = people::owner(house).map(|p| p.name).ok();
        let everybody = match family.members.as_slice() {
            [] => "the family".into(),
            all => all.join(", "),
        };
        let bullets = |rules: Vec<String>| match rules.as_slice() {
            [] => "- none so far".into(),
            some => format!("- {}", some.join("\n- ")),
        };
        let values = [
            code.display().to_string(),
            format!("{}-W{:02}", week.year(), week.week()),
            monday.format("%A %B %-d").to_string(),
            sunday.format("%A %B %-d").to_string(),
            everybody.clone(),
            owner.unwrap_or(everybody),
            bullets(family.meal_planning.rules()),
            bullets(family.training.rules()),
        ];
        facts.extend(FACTS.into_iter().zip(values));
        Ok(Self(facts))
    }

    pub fn fill(&self, text: &str) -> Result<String> {
        replace(text, |name| {
            let found = self.0.get(name).cloned();
            found.with_context(|| format!("this house has nobody for {name:?}"))
        })
    }
}

/// The helper for a kind of work, by roster name. Work that is nobody's goes to the point of
/// contact.
pub fn helper(house: &House, domain: Domain) -> Option<String> {
    let speaker = || people::point_of_contact(house);
    if domain == Domain::Coordination {
        return speaker();
    }
    let roster = OwnerMap::load(&house.root);
    roster
        .owner_for_domain(domain)
        .map(Into::into)
        .or_else(speaker)
}

/// Whether the text only refers to things that exist. Better to hear about it when the house starts
/// than on the day of the job.
pub fn check(text: &str) -> Result<()> {
    let known = |name: &str| FACTS.contains(&name) || HELPERS.iter().any(|d| d.slug() == name);
    let check = |name: &str| match known(name) {
        true => Ok(String::new()),
        false => bail!("{{{{{name}}}}} means nothing"),
    };
    replace(text, check).map(drop)
}

fn replace(text: &str, value: impl Fn(&str) -> Result<String>) -> Result<String> {
    let mut done = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("{{") {
        let (name, after) = after.split_once("}}").context("a `{{` has no `}}`")?;
        done += before;
        done += &value(name.trim())?;
        rest = after;
    }
    Ok(done + rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROSTER: &str = "[household]\nmembers=['Ada','Ben']\npoint_of_contact='olga'\n\
                          [household.meal_planning]\nnotes='No fish two nights running.'\n\
                          [[agent]]\nid='olga'\nname='Olga'\ndomains=['calendar']\n\
                          [[agent]]\nid='carl'\nname='Chef Carl'\ndomains=['cooking']\n";

    fn wording(day: &str) -> Wording {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".wg")).unwrap();
        std::fs::write(dir.path().join("household.toml"), ROSTER).unwrap();
        let house = House::new(&dir.path().join(".wg")).unwrap();
        Wording::new(&house, Path::new("/opt/casa"), day.parse().unwrap()).unwrap()
    }

    #[test]
    fn names_the_people_the_rules_and_the_week() {
        let text = "{{cooking}}, {{coordination}}, {{workouts}}; {{family}}; {{owner}}\n\
                    {{meal_rules}}\n{{training_rules}}\n{{casa}}/x plans/{{next_week}}.md";
        assert_eq!(
            wording("2026-12-18").fill(text).unwrap(),
            "Chef Carl, Olga, Olga; Ada, Ben; Ada, Ben\n- No fish two nights running.\n- none so far\n\
             /opt/casa/x plans/2026-W52.md"
        );
        check(text).unwrap();
    }

    #[test]
    fn next_week_is_the_one_after_this_whatever_the_day() {
        let dates = |day| {
            wording(day)
                .fill("{{next_week}}: {{next_monday}} to {{next_sunday}}")
                .unwrap()
        };
        let expected = "2026-W52: Monday December 21 to Sunday December 27";
        for day in ["2026-12-14", "2026-12-18", "2026-12-20"] {
            assert_eq!(dates(day), expected, "{day}");
        }
        // The week that the year ends in has a number of its own.
        let expected = "2026-W53: Monday December 28 to Sunday January 3";
        assert_eq!(dates("2026-12-25"), expected);
        assert!(dates("2027-01-01").starts_with("2027-W01"));
    }

    #[test]
    fn a_slip_in_the_text_is_found_before_the_job_is_due() {
        for wrong in ["{{next_weak}}", "{{next_week"] {
            assert!(check(wrong).is_err(), "{wrong}");
        }
        check("$(node \"$CASA_CODE/x.mjs\") { } and nothing else").unwrap();
    }
}
