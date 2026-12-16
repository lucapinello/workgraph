"""What the house does at a certain time because somebody asked for it, or the plan says so."""
import datetime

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
        says = lambda: self.casa("keeper", "status").stdout
        self.until("it cannot be sent", lambda: "Problem with sending reminders" in says(), 150)
        self.assertEqual(self.heard(SAM, "⏰"), [])
        deaf = lambda: self.casa("telegram", "health").returncode == 1
        self.until("the house knows that it hears nothing", deaf)
        self.assertLess(self.telegram.refused, 60, "it asks less and less often")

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

    def test_from_the_kitchen_screen_when_the_week_has_no_plan(self):
        kitchen = ("telegram", "web-inbound", "--sender", "Sam", "--default-owner", "ada")
        asked = self.casa(*kitchen, "--message", "remind me tomorrow at 9am to call the vet")
        self.assertEqual(asked.returncode, 0, asked.stderr)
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
