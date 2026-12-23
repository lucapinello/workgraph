"""Who gets into the house over Telegram, and who doesn't."""
from house import ADA, BEN, GROUP, KIM, SAM, HouseTest
from website import Website

SOMEBODY, THEIR_GROUP = "6660001", "-6660"
NOT_YET = "I don't recognise you yet"


class Door(HouseTest):
    def setUp(self):
        super().setUp()
        self.website = Website(self.root)
        self.addCleanup(self.website.close)
        self.env["CASA_GATEWAY_URL"] = self.website.url
        self.open_the_house("listen")
        self.claude_will_say("Pasta tonight.")

    def in_the_group(self, group, text):
        """Sam writes there, and gets an answer in the same place."""
        self.telegram.writes(SAM, ADA, text, group=group)
        self.until(text, lambda: self.telegram.to(group))
        self.assertEqual({m.text for m in self.telegram.to(group)}, {"Pasta tonight."})

    def groups(self):
        """The numbers that the bots' settings have for the family's group."""
        lines = (self.root / ".wg/notify.toml").read_text().splitlines()
        return [line.split('"')[1] for line in lines if line.startswith("chat_id")]

    def test_a_stranger_in_private(self):
        job = self.add("Find a cake", "--after", self.add("Sam, which one?", "--assign", "Sam"))
        everything = ["/start", "/week", "/reminders", "/shopping", "/dinner", "/status", f"/fail {job}"]
        everything += ["what's for dinner?", "add lemons to the shopping list", "who are you all?"]
        everything += ["remind me tomorrow at 9am to call the vet", "YES"]
        for words in everything:
            self.telegram.writes(SOMEBODY, ADA, words)
        self.telegram.sends(SOMEBODY, ADA, voice=b"what are they doing on Friday")
        self.telegram.sends(SOMEBODY, ADA, photo=b"a list")
        self.telegram.writes(SAM, BEN, "what's for dinner?")
        self.until("Sam is answered", lambda: self.newest() == "Pasta tonight.")

        [line] = self.telegram.to(SOMEBODY)
        self.assertIn(NOT_YET, line.text)
        self.assertNotIn("Sam", line.text, "they don't even learn who lives here")
        self.assertEqual(len(self.told("chat")), 1, "nobody thought about any of it")
        self.assertFalse((self.root / ".casa/reminders-adhoc.json").exists())
        self.assertNotEqual(self.status(job), "failed")

    def test_a_strangers_own_group(self):
        for words in ("/week", "Ada, what's for dinner?", "hello everybody"):
            self.telegram.writes(SOMEBODY, ADA, words, group=THEIR_GROUP)
        self.in_the_group(GROUP, "Ada, what's for dinner?")
        self.assertEqual({m.chat for m in self.telegram.sent}, {GROUP})
        feed = (self.root / ".casa/group-feed.jsonl").read_text()
        self.assertNotIn("hello everybody", feed, "and the kitchen screen shows nothing of it")

    def test_a_new_group_of_the_familys(self):
        new = "-100777"
        question = lambda: [m for m in self.telegram.to(SAM) if m.markup]
        for words in ("Ada, are you there?", "hello?"):
            self.telegram.writes(SAM, ADA, words, group=new)
        self.until("Sam is asked", question)
        [asked] = question()
        self.assertIn("You just wrote in the group \u201cLarks and friends\u201d", asked.text)
        self.assertEqual(self.telegram.to(new), [])

        self.telegram.taps(asked, "Yes, that's our group")
        self.until("Sam reads that it is", lambda: "our group from now on" in self.newest())
        self.assertEqual(self.groups(), [new, new])
        self.in_the_group(new, "Ada, what's for dinner?")
        self.telegram.writes(SAM, ADA, "is anybody still here?", group=GROUP)
        self.a_round_later()
        self.assertEqual(self.telegram.to(GROUP), [], "nobody listens in the old one")
        self.assertEqual(len(question()), 1, "nor asks about it")

    def test_one_that_is_not_the_familys(self):
        self.telegram.writes(SAM, ADA, "Ada, what's for dinner?", group=THEIR_GROUP)
        asked = self.until("Sam is asked", lambda: [m for m in self.telegram.to(SAM) if m.markup])
        self.telegram.taps(asked[0], "No, stay quiet there")
        self.until("Sam reads that", lambda: "stay quiet there" in self.newest())
        self.telegram.writes(SAM, ADA, "Ada, and tomorrow?", group=THEIR_GROUP)
        self.in_the_group(GROUP, "Ada, what's for dinner?")
        self.assertEqual(self.telegram.to(THEIR_GROUP), [])
        self.assertEqual(self.groups(), [GROUP, GROUP])

    def test_telegram_gives_the_group_a_new_number(self):
        new = "-1001009"
        for bot in (ADA, BEN):
            self.telegram.moves(GROUP, new, bot, SAM)
        self.in_the_group(new, "Ada, what's for dinner?")
        self.assertEqual(self.groups(), [new, new])
        self.asks_on_the_website("Ben, and for tomorrow?")
        self.assertEqual(len(self.telegram.to(new)), 2, "the kitchen screen's copy goes there too")

    def test_somebody_who_was_invited(self):
        self.telegram.writes(KIM, BEN, "/start")
        read = lambda: [m.text for m in self.telegram.to(KIM)]
        self.until("Kim reads how to join", lambda: "Reply YES" in " ".join(read()))
        self.telegram.writes(KIM, BEN, "yes")
        self.until("Kim has joined", lambda: "Welcome aboard, Kim" in read()[-1])
        self.telegram.writes(KIM, BEN, "what's for dinner?")
        self.until("and is answered", lambda: read()[-1] == "Pasta tonight.")

    def test_a_stranger_who_came_by_a_link(self):
        """Only the website knows which links it gave out, and to whom."""
        self.website.invites["fresh"] = "Vera"
        read = lambda: [m.text for m in self.telegram.to(SOMEBODY)]
        for count, link in enumerate(("login_old", "join_old", "join_fresh"), 1):
            self.telegram.writes(SOMEBODY, ADA, f"/start {link}")
            self.until(link, lambda: len(read()) == count)
        self.assertIn("sign-in link expired", read()[0])
        self.assertIn("invite has expired", read()[1])
        self.assertIn("Welcome to the household, Vera!", read()[2])
        came = [("old", SOMEBODY), ("old", SOMEBODY), ("fresh", SOMEBODY)]
        self.assertEqual(self.website.came_by_a_link, came)


class NoGroupYet(HouseTest):
    """They wrote to the helpers one by one so far, and now they have made a group."""

    def test_it_becomes_the_familys_with_one_tap(self):
        bots = self.root / ".wg/notify.toml"
        bots.write_text(bots.read_text().replace(f'chat_id = "{GROUP}"\n', ""))
        self.open_the_house("listen")
        self.claude_will_say("Pasta tonight.")
        self.telegram.writes(SAM, BEN, "hello everybody", group=GROUP)
        asked = self.until("Sam is asked", lambda: [m for m in self.telegram.to(SAM) if m.markup])
        self.assertIn("Is it your family's group?", asked[0].text)
        self.telegram.taps(asked[0], "Yes, that's our group")
        self.until("it is theirs", lambda: bots.read_text().count(f'chat_id = "{GROUP}"') == 2)
        self.asks_on_the_website("Ben, what's for dinner?")
        self.assertEqual([m.text for m in self.telegram.to(GROUP)], ["Pasta tonight."])
