"""What somebody hears who writes to a helper."""
import datetime
import time

from house import ADA, BEN, GROUP, SAM, HouseTest


class Chat(HouseTest):
    def setUp(self):
        super().setUp()
        self.plan(datetime.datetime.now() - datetime.timedelta(days=7), "Trip to Rome")
        self.open_the_house("listen")

    def test_a_week_without_a_plan(self):
        self.claude_will_say("Nobody has made a plan for this week yet.")
        self.telegram.writes(SAM, ADA, "are we free tonight, and what's for dinner?")
        self.until("Ada answers", lambda: self.telegram.to(SAM))
        [told] = self.told("chat")
        self.assertIn("NO PLAN", told)
        self.assertNotIn("Rome", told, "that was last week")

        self.telegram.writes(SAM, ADA, "add lemons to the shopping list")
        this_week = self.root / f".casa/shopping/{datetime.date.today():%G-W%V}.json"
        self.until("this week has a list", this_week.exists)
        self.assertIn("lemons", this_week.read_text())

    def test_the_same_question_again(self):
        self.claude_will_say("Pasta tonight.")
        for times in (1, 2):
            self.telegram.writes(SAM, ADA, "what's for dinner?")
            self.until("Ada answers", lambda: len(self.telegram.to(SAM)) == times)
            time.sleep(1.1)  # the same words in the same second are the same message
        self.assertEqual({m.text for m in self.telegram.to(SAM)}, {"Pasta tonight."})
        self.assertIn("Sam: what's for dinner?\nYou: Pasta tonight.\n", self.told("chat")[1])

    def test_who_is_heard_in_the_group(self):
        answers = lambda: [(m.bot, m.text) for m in self.telegram.to(GROUP)]

        def says(text, by=None, answer="I heard that."):
            """Sam writes in the group, where Kim reads it too."""
            expected = [*answers(), (by, answer)]
            self.claude_will_say(answer)
            self.telegram.writes(SAM, ADA, text, group=GROUP)
            if by:
                self.until(text, lambda: answers() == expected)

        says("maybe noodles")
        says("What's on today?", ADA, "Nothing today.")
        says("not bad")
        says("Ben, any idea for Friday?", BEN, "Fish or noodles?")
        says("noodles", BEN, "Noodles it is.")
        self.assertIn("You: Fish or noodles?\n", self.told("chat")[-1])
        says("and with what?", BEN, "With lemon.")

    def test_a_piece_of_work(self):
        self.claude_will_say("Let me see.\nTASK_CREATE: find a cake for Saturday")
        (self.dir / "takes").write_text("25")
        self.telegram.writes(SAM, BEN, "can you find us a cake for Saturday?")
        heard = lambda: [m.text for m in self.telegram.to(SAM)]
        self.until("it is done", lambda: "Done!" in heard()[-1] if heard() else False, 120)
        _, started, done = heard()
        self.assertIn("on it 🍳", started)
        self.assertEqual(done, "Done! Find a cake for Saturday ✅")
        self.assertEqual(self.telegram.to(GROUP), [])
        [told] = self.told("find-a-cake-for-saturday")
        self.assertIn("looks after the", told, "whoever does it knows who they are")

    def test_a_piece_of_work_with_a_question(self):
        self.claude_will_say("Let me see.\nTASK_CREATE: find a cake for Saturday")
        (self.dir / "takes").write_text("10")
        self.telegram.writes(SAM, BEN, "can you find us a cake for Saturday?")
        cake = "find-a-cake-for-saturday"
        self.until("Ben is at it", lambda: self.status(cake) == "in-progress")
        leaves = lambda *what: self.casa("add", *what, WG_TASK_ID=cake).stdout.strip()
        asking = leaves("Ben here - with candles?", "--assign", "Sam", "--choice", "yes=Yes, six")
        order = leaves("Order the cake", "--after", asking)
        self.until_done(cake)
        question = self.until(
            "Sam is asked", lambda: next((m for m in self.telegram.to(SAM) if "candles" in m.text), None)
        )
        self.a_round_later()
        self.assertNotIn("Done!", self.newest(), "nobody has ordered it yet")

        self.telegram.taps(question, "Yes, six")
        self.until_done(asking, order)
        self.until("it is done", lambda: self.newest() == "Done! Find a cake for Saturday ✅")
