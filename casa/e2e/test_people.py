"""Questions to somebody in the family, and what happens with the answers."""
import datetime
import json

from house import ADA, BEN, BOT, GROUP, KIM, SAM, HouseTest


class Questions(HouseTest):
    def setUp(self):
        super().setUp()
        self.open_the_house("listen")

    def asked(self, word):
        """The message that puts this question to Sam."""
        return self.until(
            f"Sam is asked: {word}",
            lambda: next((m for m in self.telegram.to(SAM) if word in m.text and m.markup), None),
        )

    def test_one_with_buttons(self):
        question = "Ada here - are you home on Friday?"
        choices = ("--choice", "yes=Yes, at home", "--choice", "no=No, away")
        asking = self.add(question, "-d", "Internal note.", "--assign", "Sam", *choices)
        plan = self.add("Plan Friday", "--after", asking)
        message = self.asked("Friday")
        self.assertNotIn("Internal", message.text)
        self.assertNotIn(asking, message.text)
        self.assertEqual(self.status(plan), "open", "the plan waits for the answer")

        self.telegram.taps(message, "No, away")
        self.until_done(asking, plan)
        [told] = self.told(plan)
        self.assertIn(f"The house asked: {question}\nThe answer: No, away", told)
        self.telegram.taps(message, "Yes, at home")
        self.until("a second tap changes nothing", lambda: "already settled" in self.newest())
        self.assertEqual(self.telegram.to(GROUP), [])

    def test_one_in_their_own_words(self):
        asking = self.add("Ada here - what should we bring on Sunday?", "--assign", "Sam")
        message = self.asked("Sunday")
        self.assertIn("force_reply", message.markup)
        said = "lemon cake and two chairs, but don’t bring the dog"  # with a phone's apostrophe
        self.telegram.types(message, said)
        self.until_done(asking, f"{asking}-answered")
        self.until("Sam reads that it arrived", lambda: self.newest().startswith("Got it"))
        [told] = self.told(f"{asking}-answered")
        self.assertIn(said, told)
        self.assertIn("Make it so.", told, "what the house does with an answer")

    def test_whoever_asks_also_writes(self):
        asks = 'RUN: casa-wg add "Are you home on {0}?" --id {0} --assign Sam --confirm'
        self.add("Are you home on Sunday?", "--assign", "Sam")
        self.assertEqual(self.asked("Sunday").bot, BEN, "the one Sam knows")
        self.add("Plan Monday", "-d", asks.format("Monday"), "--assign", "ada")
        self.assertEqual(self.asked("Monday").bot, ADA)
        self.telegram.strangers = {ADA}
        self.add("Plan Tuesday", "-d", asks.format("Tuesday"), "--assign", "ada")
        question = self.asked("Tuesday")
        self.assertEqual(question.bot, BEN, "Sam has never written to Ada")
        self.telegram.taps(question, "Looks good")
        self.until_done("Tuesday")

    def test_one_answered_in_passing(self):
        asking = self.add("Ada here - what should we bring on Sunday?", "--assign", "Sam")
        self.asked("Sunday")
        told = lambda who: self.casa("telegram", "compose-prompt", "--sender", who, "--message", "hi")
        self.assertIn(f"- [{asking}] Ada here", told("Sam").stdout)
        self.assertNotIn(asking, told("Kim").stdout, "nobody asked Kim")

        says = f"Lovely, thank you!\nANSWER [{asking}]: a lemon cake"
        self.claude_will_say(says)
        self.telegram.writes(SAM, BEN, "I'll make a lemon cake for Sunday")
        self.until_done(asking, f"{asking}-answered")
        self.assertIn("a lemon cake", self.told(f"{asking}-answered")[0])
        self.assertIn("The message below is from Sam", self.told("chat")[0])
        self.assertFalse([m for m in self.telegram.to(SAM) if "ANSWER" in m.text])

    def test_answers_from_the_kitchen_screen_are_applied_one_at_a_time(self):
        tasks = [
            self.add(f"{who}, are you in on {day}?", "-d", "RUN: sleep 4", "--assign", who)
            for who, day in (("Kim", "Monday"), ("Sam", "Tuesday"))
        ]
        self.until("both wait", lambda: self.status(*tasks) == ["waiting"] * 2)
        for task in tasks:
            self.wg("msg", "send", task, "Yes, all evening", "--from", "kiosk")
        answers = [f"{task}-answered" for task in tasks]
        self.until_done(*tasks, *answers, seconds=150)
        first, second = sorted(map(self.task, answers), key=lambda t: t["started_at"])
        self.assertLessEqual(first["completed_at"], second["started_at"])

    def test_an_answer_waits_until_the_helper_who_asked_is_finished(self):
        ask = 'casa-wg add "Sam, pizza on Saturday?" --id pizza --assign Sam --confirm'
        writing = self.add("Write the plan", "-d", f"RUN: {ask}\nRUN: sleep 40")
        self.telegram.taps(self.asked("pizza"), "Looks good")
        self.until_done("pizza", seconds=30)
        self.assertEqual(self.status(writing, "pizza-answered"), ["in-progress", None])
        self.until_done("pizza-answered", seconds=150)
        answered = self.task("pizza-answered")["started_at"]
        self.assertLessEqual(self.task(writing)["completed_at"], answered)

    def test_somebody_who_has_not_joined_on_telegram(self):
        self.add("Kim, are you in?", "--assign", "Kim")
        says = lambda: self.casa("keeper", "status").stdout
        self.until("the keeper says so", lambda: "has not joined the house on Telegram" in says())
        self.assertEqual(self.telegram.to(KIM) + self.telegram.to(GROUP), [])

    def test_somebody_known_only_by_their_at_name(self):
        known = self.root / ".wg/agency/bindings/telegram.yaml"
        people = known.read_text().replace(f"'{KIM}'", "kim_l")
        known.write_text(people.replace("confirmed: false", "confirmed: true"))
        self.claude_will_say("Hello Kim!")
        self.add("Kim, are you in?", "--assign", "Kim")
        self.a_round_later()
        self.assertEqual(self.telegram.sent, [], "a bot can't write to a name")
        self.telegram.writes(KIM, BEN, "good morning", at_name="Kim_L")
        asked = lambda: [m for m in self.telegram.to(KIM) if "are you in" in m.text]
        self.until("Kim gets the question", asked)


class AtTheFamilysTablet(HouseTest):
    """It hangs in the kitchen, and nobody has to sign in there to use it."""

    def asks(self, text):
        self.asks_on_the_website(text, who="Kitchen")
        return self.telegram.to(GROUP)[-1].text

    def test_they_are_answered(self):
        self.claude_will_say("Pasta tonight.")
        self.assertEqual(self.asks("Ben, what's for dinner?"), "Pasta tonight.")
        self.assertIn("it could be any of them", self.told("chat")[0])

        self.open_the_house("listen")
        self.claude_will_say("Let me see.\nTASK_CREATE: find a cake for Saturday")
        self.assertIn("Let me see.", self.asks("Ben, find us a cake for Saturday"))
        so_far = len(self.telegram.to(GROUP))
        news = lambda: [m.text for m in self.telegram.to(GROUP)[so_far:]]
        self.assertIn("cake", self.until("they hear how it went", news)[0])

    def test_a_reminder_from_there_is_for_everybody(self):
        self.assertIn("remind everybody", self.asks("remind me tomorrow at 9am to call the vet"))
        kept = json.loads((self.root / ".casa/reminders-adhoc.json").read_text())["reminders"]
        self.assertEqual([r["recipient"] for r in kept], [""])
        self.assertIn("all the vet", self.asks("what reminders do we have?"))

    def test_what_is_somebodys_own_is_not_told_there(self):
        self.asks_on_the_website("remind me tomorrow at 9am to hide the present", who="Sam")
        self.assertNotIn("present", self.asks("what reminders do we have?"))


class NotEverybodyHasABot(HouseTest):
    """Telegram lets nobody make many bots at once, so a family begins with some of them."""

    def setUp(self):
        super().setUp()
        family = self.root / "household.toml"
        cleo = '[[agent]]\nid = "cleo"\nname = "Cleo"\nemoji = "🏃"\ndomains = ["workouts"]\n'
        family.write_text(f"{family.read_text()}\n{cleo}")
        bots = [BOT.format(name=n, id=i, group=GROUP) for n, i in (("cleo", "333"), ("ben", BEN))]
        (self.root / ".wg/notify.toml").write_text("".join(bots))

    def test_the_others_speak_for_the_one_who_has_none(self):
        in_two_minutes = datetime.datetime.now() + datetime.timedelta(minutes=2)
        self.plan(in_two_minutes, "⏰ Put the bins out")  # Ada's, like the whole calendar
        self.claude_will_say("Only the bins.")
        self.open_the_house("listen")
        self.telegram.writes(SAM, BEN, "what's on the calendar today?", group=GROUP)
        heard = lambda word: [m.bot for m in self.telegram.to(GROUP) if word in m.text]
        self.until("somebody answers", lambda: heard("Only the bins."))
        self.until("somebody reminds them", lambda: heard("Put the bins out"), 200)
        self.assertEqual({m.bot for m in self.telegram.sent}, {BEN}, "the family's next helper")

    def test_on_the_website_each_of_them_answers(self):
        self.claude_will_say("Slowly, and not too far.")
        self.open_the_house()
        self.asks_on_the_website("Ada, how do I begin to run?", "--owner", "ada")
        self.assertEqual(self.on_the_website("Slowly"), ["ada"])
        [copy] = self.telegram.to(GROUP)
        self.assertEqual((copy.bot, copy.text), (BEN, "🗓 Ada: Slowly, and not too far."))


class NoGroupYet(HouseTest):
    """A family whose members only write to the helpers one by one."""

    def setUp(self):
        super().setUp()
        bots = self.root / ".wg/notify.toml"
        bots.write_text(bots.read_text().replace(f'chat_id = "{GROUP}"\n', ""))
        self.claude_will_say("Pasta with lemon.")

    def test_they_are_answered_where_they_write(self):
        self.open_the_house("listen")
        self.telegram.writes(SAM, BEN, "Any idea for dinner?")
        self.until("an answer in private", lambda: self.newest() == "Pasta with lemon.")

        self.asks_on_the_website("Ben, and for tomorrow?")
        self.assertEqual(self.on_the_website("lemon"), ["ben"])
        self.assertEqual(len(self.telegram.sent), 1, "what they ask there, they read there")

    def test_what_is_for_everybody_goes_to_whoever_looks_after_the_house(self):
        in_a_minute = datetime.datetime.now() + datetime.timedelta(minutes=1)
        self.plan(in_a_minute, "⏰ Put the bins out")
        self.open_the_house()
        self.until("Sam is reminded", lambda: "Put the bins out" in self.newest(), 150)
        asked = self.casa("feedback", "ask", "--dish", "Lentil soup", "--force", "--send")
        self.assertEqual(asked.returncode, 0, asked.stderr)
        self.assertIn("entil soup", self.newest())
