"""Questions to somebody in the family, and what happens with the answers."""
import json

from house import BEN, GROUP, KIM, SAM, HouseTest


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

    def newest(self):
        return self.telegram.to(SAM)[-1].text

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
        self.telegram.types(message, "lemon cake and two chairs")
        self.until_done(asking, f"{asking}-answered")
        self.until("Sam reads that it arrived", lambda: self.newest().startswith("Got it"))
        [told] = self.told(f"{asking}-answered")
        self.assertIn("lemon cake and two chairs", told)
        self.assertIn("Make it so.", told, "what the house does with an answer")

    def test_one_answered_in_passing(self):
        asking = self.add("Ada here - what should we bring on Sunday?", "--assign", "Sam")
        self.asked("Sunday")
        told = lambda who: self.casa("telegram", "compose-prompt", "--sender", who, "--message", "hi")
        self.assertIn(f"- [{asking}] Ada here", told("Sam").stdout)
        self.assertNotIn(asking, told("Kim").stdout, "nobody asked Kim")

        says = f"Lovely, thank you!\nANSWER [{asking}]: a lemon cake"
        (self.dir / "claude-says").write_text(json.dumps(says))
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
        (self.dir / "claude-says").write_text('"Hello Kim!"')
        self.add("Kim, are you in?", "--assign", "Kim")
        self.a_round_later()
        self.assertEqual(self.telegram.sent, [], "a bot can't write to a name")
        self.telegram.writes(KIM, BEN, "good morning", at_name="Kim_L")
        asked = lambda: [m for m in self.telegram.to(KIM) if "are you in" in m.text]
        self.until("Kim gets the question", asked)
