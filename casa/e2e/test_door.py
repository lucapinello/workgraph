"""Who gets into the house over Telegram, and who doesn't."""
from house import ADA, BEN, GROUP, KIM, SAM, HouseTest
from telegram import NOBODY
from website import Website

SOMEBODY, THEIR_GROUP = "6660001", "-6660"
NOT_YET = "I don't recognise you yet"


class AtTheDoor(HouseTest):
    def setUp(self):
        super().setUp()
        self.website = Website(self.root)
        self.addCleanup(self.website.close)
        self.env["CASA_GATEWAY_URL"] = self.website.url
        self.before()
        self.open_the_house("listen")
        self.claude_will_say("Pasta tonight.")

    def before(self):
        """What is different in this house."""

    def edit(self, file, old, new):
        file = self.root / ".wg" / file
        self.assertIn(old, file.read_text())
        file.write_text(file.read_text().replace(old, new))

    def in_the_group(self, group, text):
        """Sam writes there, and gets an answer in the same place."""
        self.telegram.writes(SAM, ADA, text, group=group)
        self.until(text, lambda: self.telegram.to(group))
        self.assertEqual({m.text for m in self.telegram.to(group)}, {"Pasta tonight."})

    def groups(self):
        """The numbers that the bots' settings have for the family's group."""
        lines = (self.root / ".wg/notify.toml").read_text().splitlines()
        return [line.split('"')[1] for line in lines if line.startswith("chat_id")]

    def asked(self, chat=SAM):
        """The question whose group that is."""
        [question] = self.until("somebody is asked", lambda: [m for m in self.telegram.to(chat) if m.markup])
        return question


class Door(AtTheDoor):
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
        # The house may ask them which cake before or after that.
        read = lambda: [m.text for m in self.telegram.to(SAM)]
        self.until("Sam is answered", lambda: "Pasta tonight." in read())

        [line] = self.telegram.to(SOMEBODY)
        self.telegram.types(line, "chocolate")
        self.telegram.writes(SAM, BEN, "and tomorrow?")
        self.until("Sam is answered again", lambda: len(self.telegram.to(SAM)) == 3)
        self.assertEqual(self.telegram.to(SOMEBODY), [line])
        self.assertIn(NOT_YET, line.text)
        self.assertNotIn("Sam", line.text, "they don't even learn who lives here")
        self.assertEqual(len(self.told("chat")), 2, "nobody thought about any of it")
        self.assertFalse((self.root / ".casa/reminders-adhoc.json").exists())
        self.assertNotEqual(self.status(job), "failed")

    def test_a_strangers_own_group(self):
        for words in ("/week", "Ada, what's for dinner?", "hello everybody"):
            self.telegram.writes(SOMEBODY, ADA, words, group=THEIR_GROUP)
        self.telegram.writes(KIM, ADA, "Ada, are you there?", group="-5550009")  # who hasn't joined yet
        self.in_the_group(GROUP, "Ada, what's for dinner?")
        self.assertEqual({m.chat for m in self.telegram.sent}, {GROUP})
        feed = (self.root / ".casa/group-feed.jsonl").read_text()
        self.assertNotIn("hello everybody", feed, "and the kitchen screen shows nothing of it")

    def test_a_new_group_of_the_familys(self):
        new = "-100777"
        for words in ("Ada, are you there?", "hello?"):
            self.telegram.writes(SAM, ADA, words, group=new)
        asked = self.asked()
        self.assertIn("You just wrote in the group \u201cLarks and friends\u201d", asked.text)
        self.assertEqual(self.telegram.to(new), [])

        self.telegram.taps(asked, "Yes, that's our group")
        self.until("Sam reads that it is", lambda: "our group from now on" in self.newest())
        self.assertEqual(self.groups(), [new, new])
        self.in_the_group(new, "Ada, what's for dinner?")
        self.telegram.writes(SAM, ADA, "is anybody still here?", group=GROUP)
        self.a_round_later()
        self.assertEqual(self.telegram.to(GROUP), [], "nobody listens in the old one")
        self.assertEqual(self.asked(), asked, "nor asks about it")

    def test_one_that_is_not_the_familys(self):
        self.telegram.writes(SAM, ADA, "Ada, what's for dinner?", group=THEIR_GROUP)
        self.telegram.taps(self.asked(), "No, stay quiet there")
        self.until("Sam reads that", lambda: "stay quiet there" in self.newest())
        self.telegram.writes(SAM, ADA, "Ada, and tomorrow?", group=THEIR_GROUP)
        self.in_the_group(GROUP, "Ada, what's for dinner?")
        self.assertEqual(self.telegram.to(THEIR_GROUP), [])
        self.assertEqual(self.groups(), [GROUP, GROUP])

    def test_telegram_gives_the_group_a_new_number(self):
        """Only the new one says so, to one of the bots, and an administrator without a name did it."""
        new = "-1001009"
        self.telegram.moves(GROUP, new, ADA, NOBODY, told_in_the_new=True)
        self.in_the_group(new, "Ada, what's for dinner?")
        self.assertEqual(self.groups(), [new, new])
        self.asks_on_the_website("Ben, and for tomorrow?")
        self.assertEqual(len(self.telegram.to(new)), 2, "the kitchen screen's copy goes there too")
        self.asks_on_the_website("Ben, and for Friday?", f"--chat-id={GROUP}")
        self.assertEqual(len(self.telegram.to(new)), 3, "and so does what was meant for the old number")

    def test_the_new_group_moves_while_sam_thinks(self):
        """Telegram does that by itself, when the bots become administrators for example."""
        old, new = "-4001", "-1004001"
        self.telegram.writes(SAM, ADA, "Ada, are you there?", group=old)
        asked = self.asked()
        self.telegram.moves(old, new, ADA, SAM)
        self.telegram.writes(SAM, ADA, "hello again?", group=new)
        self.a_round_later()
        self.telegram.taps(asked, "Yes, that's our group")
        self.until("Sam reads that it is", lambda: "our group from now on" in self.newest())
        self.assertEqual(self.groups(), [new, new])
        self.in_the_group(new, "Ada, what's for dinner?")
        self.assertEqual(self.asked(), asked, "Sam was asked once")

    def test_somebody_who_was_invited(self):
        read = lambda: [m.text for m in self.telegram.to(KIM)]
        for count, words in enumerate(("/start", "what is this?", "yes please, who are you?"), 1):
            self.telegram.writes(KIM, BEN, words)
            self.until(words, lambda: len(read()) == count)
        self.assertEqual({"Reply YES" in line for line in read()}, {True}, read())
        self.telegram.writes(KIM, BEN, "Yes! \U0001f60a")
        self.until("Kim has joined", lambda: "Welcome aboard, Kim" in read()[-1])
        self.telegram.writes(KIM, BEN, "what's for dinner?")
        self.until("and is answered", lambda: read()[-1] == "Pasta tonight.")

    def test_nobody_waits_for_a_stranger(self):
        self.telegram.slow_for[SOMEBODY] = 25
        self.telegram.writes(SOMEBODY, BEN, "hi")
        self.telegram.writes(SAM, BEN, "/week")
        self.until("Sam is answered", lambda: self.telegram.to(SAM), 15)
        self.telegram.slow_for.clear()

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

        self.telegram.writes(SAM, ADA, "/start login_sams", group=GROUP)
        for guess in range(9):
            self.telegram.writes("6660002", ADA, f"/start login_{guess}")
        self.in_the_group(GROUP, "Ada, what's for dinner?")
        tried = [link for link, _ in self.website.came_by_a_link[3:]]
        self.assertEqual(tried, ["0", "1", "2", "3", "4"], "nobody guesses for ever, and in a group nobody signs in")


class NoGroupYet(AtTheDoor):
    """They wrote to the helpers one by one so far, and now they have made a group."""

    def before(self):
        self.edit("notify.toml", f'chat_id = "{GROUP}"\n', "")

    def test_it_becomes_the_familys_with_one_tap(self):
        self.telegram.writes(SAM, BEN, "hello everybody", group=GROUP)
        self.assertIn("Is it your family's group?", self.asked().text)
        self.telegram.taps(self.asked(), "Yes, that's our group")
        self.until("it is theirs", lambda: self.groups() == [GROUP, GROUP])
        self.asks_on_the_website("Ben, what's for dinner?")
        self.assertEqual([m.text for m in self.telegram.to(GROUP)], ["Pasta tonight."])


class NobodyWroteToThemYet(NoGroupYet):
    """The setup page has Sam's @name, and no bot may write to somebody who never wrote to it."""

    def before(self):
        super().before()
        self.edit("agency/bindings/telegram.yaml", f"'{SAM}'", "sam_l")
        self.telegram.strangers = {ADA, BEN}

    def test_it_becomes_the_familys_with_one_tap(self):
        for words in ("hello everybody", "Ada, are you there?"):
            self.telegram.writes(SAM, ADA, words, at_name="Sam_L", group=GROUP)
        asked, yes = self.asked(GROUP), "Yes, that's our group"
        self.assertEqual(asked.text, "Sam, is this our family's group? If you say yes, we answer here.")
        self.telegram.taps(asked, yes, SOMEBODY)
        self.telegram.taps(asked, yes, KIM)
        self.a_round_later()
        self.assertEqual(self.telegram.to(GROUP), [asked], "that is for Sam to say")
        self.telegram.taps(asked, yes, SAM)
        self.until("it is theirs", lambda: self.groups() == [GROUP, GROUP])
        said = lambda: [m.text for m in self.telegram.to(GROUP)]
        self.until("Sam reads that", lambda: said()[-1].endswith("from now on. I'm listening here."))
        self.telegram.writes(SAM, ADA, "Ada, what's for dinner?", group=GROUP)
        self.until("Sam is answered", lambda: said()[-1] == "Pasta tonight.")
        self.assertEqual(len(said()), 3)


class ItMovedWhileTheHouseWasOff(AtTheDoor):
    """For longer than a day. Telegram keeps no message for that long."""

    def before(self):
        self.telegram.moves(GROUP, "-1001009")

    def test_nobody_has_to_say_whose_group_it_is(self):
        self.in_the_group("-1001009", "Ada, what's for dinner?")
        self.assertEqual(self.groups(), ["-1001009", "-1001009"])
        self.assertEqual(self.telegram.to(SAM), [])


class SettingsOfTheWholeComputer(AtTheDoor):
    """The house has none of its own."""

    def before(self):
        self.file = self.root / ".wg/notify.toml"
        settings = self.file.read_text()
        self.file.unlink()
        for place in ("home/.config", "home/Library/Application Support"):  # on Linux, and on a Mac
            (self.dir / place / "worksgood").mkdir(parents=True)
            (self.dir / place / "worksgood/notify.toml").write_text(settings)

    def test_telegram_gives_the_group_a_new_number(self):
        self.telegram.moves(GROUP, "-1001009", ADA, SAM)
        self.in_the_group("-1001009", "Ada, what's for dinner?")
        self.assertFalse(self.file.exists())


class NobodyLivesHereYet(AtTheDoor):
    def before(self):
        (self.root / ".wg/agency/bindings/telegram.yaml").unlink()
        self.website.is_new = True

    def test_whoever_signs_in_first_makes_it_theirs(self):
        read = lambda: [m.text for m in self.telegram.to(SOMEBODY)]
        words = ("/start login_first", "No.", "/start login_first", "who are you?", "Yes!")
        for count, words in enumerate(words, 1):
            self.telegram.writes(SOMEBODY, ADA, words)
            if words == "who are you?":
                self.telegram.writes("6660002", ADA, "yes")
            self.until(words, lambda: len(read()) == count)
        offered, declined, again, what, theirs = read()
        self.assertIn("are you the owner?", offered)
        self.assertIn("nothing was set up", declined)
        self.assertEqual(again, offered)
        self.assertIn("Just reply YES", what)
        self.assertIn("This home is yours now, Owner", theirs)
        [founded] = self.website.founded_by
        self.assertEqual((founded["nonce"], founded["telegram_id"]), ("first", SOMEBODY))
