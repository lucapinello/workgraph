"""What the house does at a certain time because somebody asked for it, or the plan says so."""
import datetime
import json

from house import ADA, BEN, GROUP, KIM, SAM, HouseTest


class Reminders(HouseTest):
    def heard(self, chat, word):
        return [m for m in self.telegram.to(chat) if word in m.text]

    def test_remind_me(self):
        self.open_the_house("listen")
        due = datetime.datetime.now() + datetime.timedelta(minutes=2)
        self.telegram.writes(SAM, ADA, f"remind me at {due:%-I:%M%p} to take the cake out")
        self.until("Ada promises", lambda: self.heard(SAM, "✓"))

        self.telegram.refuses = (502, "Bad Gateway")
        hears = lambda: self.casa("telegram", "health").returncode == 0
        bots = lambda: json.loads(self.casa("telegram", "health", "--json").stdout)["bots"]
        in_a_row = lambda: max(bot["consecutive_failures"] for bot in bots().values())
        self.until("a bot is refused three times in a row", lambda: in_a_row() >= 3)
        self.assertTrue(hears(), "seconds of it are not deafness: nothing is lost in them")
        says = lambda: self.casa("keeper", "status").stdout
        self.until("it cannot be sent", lambda: "Problem with sending reminders" in says(), 150)
        self.assertEqual(self.heard(SAM, "⏰"), [])
        self.assertLess(self.telegram.refused, 60, "it asks less and less often")
        self.until("after three minutes of it the house knows that it hears nothing", lambda: not hears(), 150)

        self.telegram.refuses = None
        [reminder] = self.until("Sam is reminded", lambda: self.heard(SAM, "⏰"), 90)
        self.assertIn("Take the cake out", reminder.text)
        self.assertEqual(reminder.bot, BEN, "from the one who may write to Sam")
        self.assertEqual(self.telegram.to(GROUP), [])

    def test_remind_somebody_else(self):
        people = self.root / ".wg/agency/bindings/telegram.yaml"
        people.write_text(people.read_text().replace("confirmed: false", "confirmed: true"))
        self.open_the_house("listen")
        self.telegram.writes(SAM, ADA, "remind Kim in 1 minute to bring the wine")
        self.telegram.writes(SAM, ADA, "remind us in 1 minute to pack")
        self.until("Ada promises both", lambda: len(self.heard(SAM, "Will do — I'll remind")) == 2)
        [wine] = self.until("Kim is reminded", lambda: self.heard(KIM, "⏰"), 150)
        self.assertIn("Bring the wine (Sam asked me to remind you)", wine.text)
        [pack] = self.until("everybody is reminded", lambda: self.heard(GROUP, "⏰"), 90)
        self.assertIn("Pack", pack.text)
        self.assertEqual(self.heard(SAM, "⏰"), [])

    def test_somebody_else_takes_a_reminder_off(self):
        """It used to be gone without a word to whoever was counting on it."""
        people = self.root / ".wg/agency/bindings/telegram.yaml"
        people.write_text(people.read_text().replace("confirmed: false", "confirmed: true"))
        self.open_the_house("listen")
        self.telegram.writes(SAM, ADA, "remind Kim tomorrow at 9am to bring the wine")
        self.until("Ada promises", lambda: self.heard(SAM, "Will do — I'll remind Kim"))
        self.telegram.writes(KIM, ADA, "cancel the reminder about the wine")
        [said] = self.until("Kim reads that it is off", lambda: self.heard(KIM, "Cancelled"))
        self.assertEqual(said.text, "Cancelled — Bring the wine ✓ I'm telling Sam that it's off.")
        [note] = self.until("Sam is told", lambda: self.heard(SAM, "⏰"), 150)
        self.assertEqual(note.text, "⏰ Kim cancelled the reminder you set for them: Bring the wine")
        self.a_round_later()
        self.assertEqual(len(self.heard(SAM, "⏰")), 1, "once")
        self.assertEqual(self.heard(KIM, "⏰"), [], "and the reminder itself is off")

    def reminders(self):
        """Every reminder the house knows of: when it comes, whom it is for, and what it says."""
        listed = self.casa("telegram", "remind", "--list", "--json").stdout
        return [(r["due"], r["recipient"], r["text"]) for r in json.loads(listed)]

    def test_from_the_kitchen_screen(self):
        now = datetime.datetime.now()
        self.asks_on_the_website("remind me in 20 minutes to turn off the oven")
        self.asks_on_the_website("remind me tomorrow at 9am to call the vet", who="Kitchen")
        [oven, vet] = self.reminders()
        self.assertEqual(oven[1:], ("Sam", "Turn off the oven"))
        minutes = (datetime.datetime.fromisoformat(oven[0]) - now).total_seconds() / 60
        self.assertTrue(19 <= minutes <= 21, f"it comes in {minutes:.0f} minutes")
        tomorrow = now + datetime.timedelta(days=1)
        self.assertEqual(vet, (f"{tomorrow:%Y-%m-%d}T09:00", "", "Call the vet"))
        self.assertEqual(self.told("chat"), [], "nobody has to think about it")
        self.claude_will_say("The vet, at nine.")
        self.asks_on_the_website("what's on tomorrow?")
        self.assertIn("⏰ Call the vet (9:00am)", self.told("chat")[-1])

    def test_from_the_kitchen_screen_in_a_week_with_a_plan(self):
        """It was written into the plan, for nine in the morning whatever was said."""
        self.plan(datetime.datetime.now(), "Swimming")
        self.test_from_the_kitchen_screen()

    def test_wherever_it_stands_and_wherever_they_say_so_it_is_taken_off(self):
        """On Telegram the house could not take one off that is in the plan."""
        tomorrow = datetime.datetime.now().replace(hour=9, minute=0) + datetime.timedelta(days=1)
        self.open_the_house("listen")
        for where in ("on Telegram", "on the kitchen screen"):
            with self.subTest(where):
                self.plan(tomorrow, "⏰ Put the bins out")
                self.casa("telegram", "remind", "--recipient", "Sam", "--add", "remind me tomorrow at 10am to call the vet")
                self.assertEqual(len(self.reminders()), 2)
                for word in ("bins", "vet"):
                    cancel = f"cancel the reminder about the {word}"
                    if where == "on Telegram":
                        said = len(self.telegram.to(SAM))
                        self.telegram.writes(SAM, ADA, cancel)
                        self.until("Ada answers", lambda: len(self.telegram.to(SAM)) > said)
                    else:
                        self.asks_on_the_website(cancel)
                self.assertEqual(self.reminders(), [])
        self.assertEqual(self.told("chat"), [], "nobody has to think about it")

    def test_one_in_the_plan_that_is_for_everybody(self):
        in_a_minute = datetime.datetime.now() + datetime.timedelta(minutes=1)
        self.plan(in_a_minute, "⏰ Put the bins out")
        listed = self.casa("telegram", "remind", "--list").stdout
        self.assertIn("Put the bins out", listed)
        self.open_the_house()
        [reminder] = self.until("the family is reminded", lambda: self.heard(GROUP, "bins"), 150)
        self.assertEqual(reminder.bot, ADA)
        self.a_round_later()
        self.assertEqual(len(self.telegram.sent), 1, "once")
