"""What the helpers are told, and how they hand work on."""
import json

from house import BEN, SAM, HouseTest


class Helpers(HouseTest):
    def setUp(self):
        super().setUp()
        self.open_the_house()

    def test_each_one_knows_what_came_before(self):
        dinners = self.add("Choose the dinners")
        shopping = self.add("Write the list", "--after", dinners, "-d", "For Saturday.")
        self.until_done(self.add("Tell the family", "--after", shopping))
        [told] = self.told(shopping)
        self.assertIn("You are one of the helpers in a family's home", told)
        self.assertIn("For Saturday.", told)
        self.assertIn("Done before this: Choose the dinners", told)
        self.assertIn(f"- wrote plans/{dinners}.md", told)
        self.assertNotIn("git push", told, "that is WG's own text for programmers")

    def test_a_helper_knows_who_it_is_and_what_it_learned(self):
        sessions = json.loads(self.casa("sessions").stdout)
        [ada] = [s["uuid"] for s in sessions if "ada" in s["aliases"]]
        summary = self.root / f".wg/chat/{ada}/session-summary.md"
        summary.write_text("Thursday is always the long day.\n")
        task = self.add("Look at the week", "--assign", "Ada")
        self.until_done(task)
        self.assertEqual(self.task(task)["agent"], self.helper("ada"))
        [told] = self.told(task)
        self.assertIn("Ada looks after the coordination of this family.", told)
        self.assertIn("Thursday is always the long day.", told)

    def test_what_the_family_wants_from_now_on(self):
        """It was written down, and nobody was ever told. What Sam says to Ben alone stays between them."""
        self.start("telegram", "listen")
        self.claude_will_say("Noted, from now on never fish on Mondays.")
        self.asks_on_the_website("never plan fish on Mondays")
        self.claude_will_say("Noted, from now on never salmon on Tuesdays.")
        self.asks_on_the_website("Ada, never plan salmon on Tuesdays")  # what is eaten is Ben's matter
        self.claude_will_say("Noted, from now on never mushrooms.")
        self.telegram.writes(SAM, BEN, "never plan mushrooms, Kim only pretends to like them")
        self.until("Ben has noted it", lambda: self.telegram.to(SAM))
        fish, mushrooms = 'Sam: "never plan fish on Mondays"', "Kim only pretends"

        # A chat with Ben on the website is a task as well, and there he answers whoever it is with.
        with_kim = ["casa-chat", "casa:channel=web-1:1", "casa:chat=kim__ben", "casa:requester=Kim"]
        for helper, knows, tags in ("Ben", True, []), ("Ada", False, []), ("Ben", False, with_kim):
            tags = [part for tag in tags for part in ("--tag", tag)]
            task = self.add("Look at next week", "--assign", helper, *tags)
            self.until_done(task)
            [told] = self.told(task)
            self.assertIn(fish, told)
            self.assertIn('never plan salmon on Tuesdays"', told, "she said that it was noted")
            self.assertEqual(mushrooms in told, knows, (helper, tags))
        self.asks_on_the_website("any ideas for dinner on Monday?", who="Kitchen")
        everybody = self.told("chat")[-1]
        self.assertIn(fish, everybody)
        self.assertNotIn(mushrooms, everybody)

    def test_they_can_say_what_they_are_doing(self):
        (self.dir / "takes").write_text("20")
        self.add("Look for the spare key", "--assign", "Ben")
        busy = lambda: self.casa("telegram", "standup", "--dry-run").stdout
        self.until("Ben says it", lambda: "right in the middle of look for the spare key" in busy())

    def test_work_for_nobody_in_particular(self):
        by_hand = self.add("Look for the spare key")
        self.add("Plan the birthday", "--id", "party", "--assign", "Ben", "-d", 'RUN: casa-wg add "Buy balloons" --id own')
        self.until_done(by_hand, "party", "own")
        whose = {task: self.task(task)["agent"] for task in (by_hand, "own")}
        self.assertEqual(whose, {by_hand: self.helper("ada"), "own": self.helper("ben")})

    def test_what_somebody_is_still_writing_is_left_alone(self):
        # Every task begins as a draft that names nobody, a question to Sam as well.
        self.wg("add", "Are you home on Friday?", "--id", "friday")
        self.a_round_later()
        self.assertIsNone(self.task("friday").get("agent"))
        self.wg("publish", "friday", "--only")
        self.until_done("friday")
        self.assertEqual(self.task("friday")["agent"], self.helper("ada"))

    def test_a_mistake_leaves_nothing_behind(self):
        cake = lambda *more: self.casa("add", "Buy the cake", "--id", "cake", *more)
        self.assertIn('no task called "candles"', cake("--after", "candles").stderr)
        self.assertIn('is called "Zoe"', cake("--assign", "Zoe").stderr)
        self.assertEqual(cake("--after", "").stdout.strip(), "cake", "after nothing")
        self.until_done("cake")

    def test_handing_on_to_a_person_and_to_another_helper(self):
        cake = 'casa-wg add "Order the cake" --id cake --assign Sam --confirm'
        # Not how they are asked to do it, but how they know it from elsewhere.
        balloons = 'wg add "Blow up balloons" --id balloons && wg publish balloons --only'
        self.add("Plan the birthday", "-d", f"RUN: {cake}\nRUN: {balloons}")
        self.until_done("balloons", seconds=120)
        self.assertEqual(len(self.told("balloons")), 1, "it was started once")
        self.assertEqual(self.task("balloons")["agent"], self.helper("ada"), "Ada looks after the house")
        self.until("Sam is asked", lambda: "Order the cake" in str(self.telegram.to(SAM)))

    def test_how_claude_is_started(self):
        task = self.add("Say hello")
        self.until_done(task)
        [how] = self.told(task, how=True)
        self.assertIn(f"folder: {self.root}\n", how)
        self.assertIn("--model opus", how, "the model of the house's settings")
        self.assertIn("CLAUDE_CODE_SAFE_MODE=1", how)
        self.assertIn("CLAUDE_CODE_OAUTH_TOKEN=a made-up sign-in", how)
        wgs_settings = self.root / "worksgood.toml"
        self.assertNotIn("sign-in", wgs_settings.read_text())
        self.wg("config", "set", "dispatcher.max_agents", "1")
        self.assertEqual(self.casa("engine", "restart").returncode, 0)
        self.assertIn("max_agents = 3", wgs_settings.read_text(), "Casa writes them anew")


class BeforeTheFirstStart(HouseTest):
    def test_work_asked_for_then_is_done_once_the_house_is_open(self):
        """It is the house's own work, and not the task list of an older Casa."""
        hello = self.add("Say hello")
        self.assertEqual(self.status(hello), "open")
        self.open_the_house()
        self.until_done(hello)
