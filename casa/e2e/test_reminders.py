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

    def test_from_the_kitchen_screen_when_the_week_has_no_plan(self):
        self.asks_on_the_website("remind me tomorrow at 9am to call the vet")
        self.assertIn("Call the vet", self.casa("telegram", "remind", "--list").stdout)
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
