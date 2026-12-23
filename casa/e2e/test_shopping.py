"""What the helpers do with the shopping list, which is on the website of the house."""
import datetime
import json
import uuid

from house import ADA, BEN, GROUP, SAM, HouseTest
from website import Website


class Shopping(HouseTest):
    def setUp(self):
        super().setUp()
        self.website = Website(self.root)
        self.addCleanup(self.website.close)
        self.env["CASA_GATEWAY_URL"] = self.website.url

    def heard(self, word, chat=SAM):
        return [m for m in self.telegram.to(chat) if word in m.text.lower()]

    def test_the_note_before_a_market_run(self):
        there = self.env.pop("CASA_GATEWAY_URL")
        self.env["CASA_GATEWAY_URL"] = "http://127.0.0.1:1"
        self.plan(datetime.datetime.now() + datetime.timedelta(minutes=14), "🛒 Market run (Sam)")
        missing = self.casa("telegram", "remind")
        self.assertIn("the shopping list could not be read", missing.stderr)

        self.env["CASA_GATEWAY_URL"] = there
        self.telegram.refuses = (502, "Bad Gateway")
        self.assertIn("Market run", self.casa("telegram", "remind").stderr)
        self.telegram.refuses = None

        self.open_the_house()
        [note] = self.until("Sam gets the note", lambda: self.heard("lemons"), 90)
        self.assertNotIn("Milk", note.text, "that one is crossed off")
        self.assertEqual(note.bot, ADA)
        self.assertEqual(self.casa("telegram", "remind").returncode, 0)
        self.assertEqual(len(self.telegram.sent), 1, "once")

    def test_a_market_run_for_whoever_has_time(self):
        self.plan(datetime.datetime.now() + datetime.timedelta(minutes=14), "🛒 Market run")
        done = self.casa("telegram", "remind")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(self.heard("lemons", GROUP)), 1)

    def test_what_is_on_the_list(self):
        self.claude_will_say("Just the fruit.")
        self.open_the_house("listen")
        self.telegram.writes(SAM, ADA, "what's on the shopping list?")
        self.until("Ada answers", lambda: self.heard("just the fruit"))
        [told] = self.told("chat")
        self.assertIn("Still to buy:\n- Greengrocer: Lemons\nAlready crossed off: Milk.", told)

        self.telegram.writes(SAM, ADA, "/shopping")
        [list] = self.until("the list itself", lambda: self.heard("lemons"))
        self.assertNotIn("Milk", list.text)

    def test_a_line_that_is_handed_over_again(self):
        """The website heard no answer to it, and tries once more."""
        turn = f"web-turn-{uuid.uuid4()}"
        for _ in range(2):
            self.asks_on_the_website("add oat milk to the shopping list", turn=turn)
        [week] = (self.root / ".casa/shopping").glob("*.json")
        self.assertEqual([row["text"] for row in json.loads(week.read_text())["added"]], ["oat milk"])
        self.assertEqual(len(self.telegram.to(GROUP)), 1)

    def the_photo_shows(self, have, need):
        says = f"The {have} are there. I put {need} on the list.\nSHOPPING_UPDATE: have=[{have}]; need=[{need}]"
        self.claude_will_say(says)

    def test_a_photo(self):
        self.the_photo_shows(have="lemons", need="eggs")
        self.open_the_house("listen")
        self.telegram.sends(SAM, BEN, photo=b"a picture of the fridge")
        [answer] = self.until("Ben answers", lambda: self.heard("eggs"))
        self.assertNotIn("SHOPPING_UPDATE", answer.text)
        self.assertEqual(self.website.crossed_off, {"Lemons": True, "Milk": True, "eggs": False})
        [told] = self.told("chat")
        self.assertIn("Lemons", told)

        self.website.crossed_off["Lemons"] = False
        self.website.refuses = True
        self.telegram.sends(SAM, BEN, photo=b"another one")
        self.until("Ben admits it", lambda: self.heard("couldn't change the shopping list"))

    def test_a_photo_holds_nobody_up(self):
        """While a helper looked at a photo, nobody else in the house was heard."""
        self.the_photo_shows(have="lemons", need="eggs")
        (self.dir / "looking-takes").write_text("25")
        self.open_the_house("listen")
        self.telegram.sends(SAM, BEN, photo=b"a picture of the fridge")
        self.until("Ben is looking at it", lambda: self.told("chat"))
        self.telegram.writes(SAM, ADA, "/shopping")
        [the_list] = self.until("Ada has the list meanwhile", lambda: self.heard("lemons"), 15)
        self.assertEqual(the_list.bot, ADA)
        self.assertEqual(self.heard("eggs"), [], "and Ben is still looking")
        [answer] = self.until("Ben answers", lambda: self.heard("eggs"), 60)
        self.assertEqual(answer.bot, BEN)

    def test_photos_sent_together(self):
        self.the_photo_shows(have="lemons", need="eggs")
        self.open_the_house("listen")
        self.telegram.sends_album(SAM, BEN, b"the fridge", b"the pantry", words="What else?")
        self.until("Ben answers", lambda: self.heard("eggs"))
        self.a_round_later()
        self.assertEqual(len(self.heard("eggs")), 1, "one answer for all of them")
        [told] = self.told("chat")
        self.assertIn("What else?", told)
        self.assertEqual(told.count("Attached photo: @"), 2)

    def test_a_photo_and_a_claude_program_that_is_too_old(self):
        (self.dir / "too-old").write_text("--restricted\n")
        self.the_photo_shows(have="lemons", need="eggs")
        self.open_the_house("listen")
        self.telegram.sends(SAM, BEN, photo=b"a picture of the fridge")
        [answer] = self.until("Ben says why", lambda: self.telegram.to(SAM))
        self.assertIn("The Claude program on the house computer is too old for it.", answer.text)
        self.assertEqual(len(self.told("chat")), 1, "it is not asked again with everything allowed")
        self.assertEqual(self.website.crossed_off, {"Lemons": False, "Milk": True})

    def test_a_voice_message(self):
        self.website.hears = "add oat milk to the shopping list"
        self.open_the_house("listen")
        self.telegram.sends(SAM, BEN, voice=b"somebody talking")
        self.until("Ben answers", lambda: self.heard("oat milk"))
