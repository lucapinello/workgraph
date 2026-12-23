"""What somebody hears who writes to a helper."""
import datetime
import json
import time
import uuid

from house import ADA, BEN, BOT, GROUP, SAM, HouseTest, a_helper, named
from model import ChatModel
from website import Website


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

    def test_what_stands_only_in_the_plan_is_on_that_day(self):
        """The planner calls that table "The week at a glance". Whoever asked was told that the day is clear."""
        self.plan(datetime.datetime.now() + datetime.timedelta(days=1), "Swimming lesson")
        self.claude_will_say("There's the swimming lesson.")
        self.telegram.writes(SAM, ADA, "what's on tomorrow?")
        self.until("Ada answers", lambda: self.telegram.to(SAM))
        [told] = self.told("chat")
        [tomorrow] = [line for line in told.splitlines() if line.startswith("- tomorrow, ")]
        self.assertIn("Swimming lesson", tomorrow)

    def test_the_same_question_again(self):
        self.claude_will_say("Pasta tonight.")
        for times in (1, 2):
            self.telegram.writes(SAM, ADA, "what's for dinner?")
            self.until("Ada answers", lambda: len(self.telegram.to(SAM)) == times)
            time.sleep(1.1)  # the same words in the same second are the same message
        self.assertEqual({m.text for m in self.telegram.to(SAM)}, {"Pasta tonight."})
        self.assertIn("Sam: what's for dinner?\nYou: Pasta tonight.\n", self.told("chat")[1])

    def test_who_is_heard_in_the_group(self):
        says = self.says_in_the_group
        says("maybe noodles")
        says("What's on today?", ADA, "Nothing today.")
        says("not bad")
        says("Ben, any idea for Friday?", BEN, "Fish or noodles?")
        says("noodles", BEN, "Noodles it is.")
        self.assertIn("You: Fish or noodles?\n", self.told("chat")[-1])
        says("and with what?", BEN, "With lemon.")

    def test_what_is_written_right_after_something_was_done_at_once(self):
        """Nobody is named in it, so the house chooses who answers. She was taken for busy for half a minute."""
        noted = lambda: [m.bot for m in self.telegram.to(GROUP) if "Will do" in m.text]
        self.telegram.writes(SAM, ADA, "remind me tomorrow at 9am to call the vet", group=GROUP)
        self.until("Ada has noted it", lambda: noted() == [ADA])
        self.telegram.writes(SAM, ADA, "remind me tomorrow at 10am to pay the milkman", group=GROUP)
        self.until("and the next one", lambda: noted() == [ADA, ADA], 20)
        self.says_in_the_group("What's on today?", ADA, "Nothing today.")

    def test_an_apostrophe_as_a_phone_types_it(self):
        """It is not the one of a keyboard, and the rules know only that: "don’t add milk" was "add milk"."""
        said = "Ben, don’t add milk to the shopping list"
        left_off = "Holding off on milk — say the word and it goes on the shopping list. 🛒"
        for way, chat, writes in (
            ("to Ben alone", SAM, lambda: self.telegram.writes(SAM, BEN, said)),
            ("in the group", GROUP, lambda: self.telegram.writes(SAM, ADA, said, group=GROUP)),
            ("on the website", GROUP, lambda: self.asks_on_the_website(said)),
        ):
            with self.subTest(way):
                heard = lambda: [m.text for m in self.telegram.to(chat)]
                before = len(heard())
                writes()
                self.until(way, lambda: len(heard()) > before)
                self.assertEqual(heard()[-1], left_off)
        self.assertFalse((self.root / ".casa/shopping").exists(), "nobody wants milk")
        self.assertEqual(len(self.on_the_website(said)), 1, "and it is shown as Sam wrote it")

    def test_a_conversation_with_a_helper_lasts_ten_minutes(self):
        """As long as on the website. After that a word in the group is the family's own again."""
        says = self.says_in_the_group
        friday, saturday = (BEN, "Fish or noodles?"), (BEN, "Rice or beans?")
        says("Ben, any idea for Friday?", *friday)
        self.minutes_pass(11)
        says("noodles")
        says("Ben, and for Saturday?", *saturday)
        self.minutes_pass(9)
        says("rice", BEN, "Rice it is.")
        heard = [(m.bot, m.text) for m in self.telegram.to(GROUP)]
        self.assertEqual(heard, [friday, saturday, (BEN, "Rice it is.")], "nothing after eleven minutes")

    def test_a_model_of_the_familys_choice_says_who_is_meant(self):
        """Where the wording doesn't. Any server will do that speaks the chat-completions protocol."""
        model = ChatModel(lambda message: "boiler" in message or "coffee" in message or "bins" in message)
        self.addCleanup(model.close)
        says = self.says_in_the_group
        says("the boiler is making a weird noise at night")
        says("What's on today?", ADA, "Nothing today.")
        self.assertEqual(model.asked, [], "this house asks nobody yet")

        with open(self.root / ".wg/config.toml", "a") as settings:
            settings.write(
                f'[router]\nstrategy = "chat"\nendpoint = "{model.url}"\n'
                'model = "some/model"\napi_key = "a made-up key"\n'
            )
        says("the boiler is making that noise again", ADA, "Somebody should look at it.")
        says("my back is killing me")
        says("What's on tomorrow?", ADA, "Nothing tomorrow.")
        self.assertEqual(
            [message for *_, message in model.asked],
            ["the boiler is making that noise again"] * 2 + ["my back is killing me"] * 2,
            "each one twice, and never what the wording says by itself",
        )
        how = {(address, name, key) for address, name, key, _ in model.asked}
        self.assertEqual(how, {("/v1/chat/completions", "some/model", "Bearer a made-up key")})

        tried = self.casa("try-router")
        self.assertEqual(
            tried.stdout,
            f"the model some/model at {model.url} is asked where the wording of a message"
            " doesn't say who is meant, and it answers.\n",
        )
        one = self.casa("try-router", "tell us a joke")
        self.assertIn("would have the house stay out of that (1.00).", one.stdout)

        # The model is gone: the wording decides alone again, and the house says why.
        model.close()
        says("the boiler is at it again")
        says("What's on on Sunday?", ADA, "Nothing on Sunday.")
        gone = self.casa("try-router")
        self.assertNotEqual(gone.returncode, 0)
        self.assertIn("doesn't answer: it could not be reached.", gone.stderr)

    def test_an_answer_comes_although_the_word_to_wait_for_it_could_not_be_sent(self):
        self.claude_will_say("Pasta tonight.")
        (self.dir / "answering-takes").write_text("9")
        self.telegram.writes(SAM, ADA, "what's for dinner?")
        self.until("Ada thinks about it", lambda: self.told("chat"))
        self.telegram.refuses = (502, "Bad Gateway")
        time.sleep(6)
        self.telegram.refuses = None
        self.until("Ada answers", lambda: self.telegram.to(SAM), 30)
        self.assertEqual([m.text for m in self.telegram.to(SAM)], ["Pasta tonight."])

    def test_a_piece_of_work(self):
        self.claude_will_say("Let me see.\nTASK_CREATE: find a cake for Saturday")
        (self.dir / "takes").write_text("25")
        self.telegram.writes(SAM, BEN, "can you find us a cake for Saturday?")
        heard = lambda: [m.text for m in self.telegram.to(SAM)]
        self.until("it is done", lambda: "Done!" in heard()[-1] if heard() else False, 120)
        _, started, done = heard()
        # Whoever is at it, with their own sign: it was a frying pan for everybody.
        self.assertIn(started, ("Ada is on it 🗓", "Ben is on it 🍲"))
        self.assertEqual(done, "Done! Find a cake for Saturday ✅")
        self.assertEqual(self.telegram.to(GROUP), [])
        [told] = self.told("find-a-cake-for-saturday")
        self.assertIn("looks after the", told, "whoever does it knows who they are")

    def test_a_confidence_is_no_piece_of_work(self):
        """The house once made a task of "Tell me what you're thinking and I'll help"."""
        answer = "A secret dinner, lovely. Tell me what you're thinking and I'll help with the timing."
        self.claude_will_say(answer)
        self.telegram.writes(SAM, BEN, "don't tell Kim, but I'm planning a surprise dinner on Saturday")
        self.until("Ben answers", lambda: self.telegram.to(SAM))
        self.a_round_later()
        self.assertEqual([m.text for m in self.telegram.to(SAM)], [answer])
        self.assertNotIn("Follow up on chat request", (self.root / ".wg/graph.jsonl").read_text())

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


class ACookBesidesWhoPlansTheMeals(HouseTest):
    """Dot cooks, and Ben plans what is eaten. Nobody is named in what Sam writes."""

    DOT = "444"

    def setUp(self):
        super().setUp()

        def wg(*args):
            done = self.wg(*args)
            self.assertEqual(done.returncode, 0, done.stderr or done.stdout)
            return done.stdout

        a_helper(wg, "dot", "cooking", named(wg("--json", "tradeoff", "list"), "Asks first"))
        family = self.root / "household.toml"
        dot = '[[agent]]\nid = "dot"\nname = "Dot"\nemoji = "🍳"\ndomains = ["cooking", "recipes"]\n'
        family.write_text(f"{family.read_text()}\n{dot}")
        with open(self.root / ".wg/notify.toml", "a") as bots:
            bots.write(BOT.format(name="dot", id=self.DOT, group=GROUP))

    def test_the_kitchen_says_what_is_for_dinner(self):
        """Reading a meal out decides nothing, and on the website the kitchen has always done it."""
        self.open_the_house("listen")
        says = self.says_in_the_group
        says("what's for dinner tonight?", self.DOT, "Pasta tonight.")
        says("any idea for dinner on Friday?", BEN, "Fish or noodles?")
        says("Ben, what's for dinner tonight?", BEN, "Pasta, as Dot says.")
        says("what\u2019s for lunch tomorrow?", self.DOT, "Soup.")  # as a phone writes it
        says("remind me what's for dinner tonight?", self.DOT, "Pasta, as I said.")  # to hear it again

    def test_and_where_a_model_lets_the_house_in(self):
        """"can you …" may be meant for Kim, so the wording decides nothing. A model says: the house. It never says who."""
        model = ChatModel(lambda message: "dinner" in message or "boiler" in message)
        self.addCleanup(model.close)
        with open(self.root / ".wg/config.toml", "a") as settings:
            settings.write(
                f'[router]\nstrategy = "chat"\nendpoint = "{model.url}"\n'
                'model = "some/model"\napi_key = "a made-up key"\n'
            )
        self.open_the_house("listen")
        says = self.says_in_the_group
        read, idea = "can you tell me what's for dinner tonight?", "can you suggest a dinner for Thursday?"
        says(read, self.DOT, "Pasta tonight.")
        says(idea, BEN, "Fish or noodles?")  # he plans what is eaten, as where the wording decides
        unmarked = "hey what's for dinner tonight"  # as on a phone: no question mark, and a word before it
        says(unmarked, self.DOT, "Still pasta.")
        boiler = "do you know why the boiler is so loud?"  # nobody's topic: whoever speaks for the house
        says(boiler, ADA, "No idea.")
        asked = [read] * 2 + [idea] * 2 + [unmarked] * 2 + [boiler] * 2
        self.assertEqual([message for *_, message in model.asked], asked)

    def test_on_the_website_too(self):
        self.open_the_house()
        self.claude_will_say("Pasta tonight.")
        self.asks_on_the_website("what's for dinner tonight?")
        self.assertEqual(self.on_the_website("Pasta"), ["dot"])
        self.claude_will_say("Fish or noodles?")
        self.asks_on_the_website("any idea for dinner on Friday?")
        self.assertEqual(self.on_the_website("noodles"), ["ben"])

    def test_what_is_written_on_the_website_is_written_to_the_house(self):
        """Sam and Kim live here. In the group a line may be meant for the other one; at the website nobody else is."""
        self.open_the_house("listen")
        self.claude_will_say("I will see to them.")
        # Nobody's topic: whoever speaks for the house, and she alone. A greeting before it calls nobody else:
        # a round of everybody would be one line here too, where every helper says what Claude was told to.
        how = self.asks_on_the_website("hey the bins are full")
        self.assertEqual(self.on_the_website("see to them"), ["ada"])
        self.assertIn("single voice (ada)", how)
        self.assertNotIn("collective", how)
        self.claude_will_say("Not on Friday.")
        self.asks_on_the_website("do we have pizza on Friday")  # no meal in the words and no question mark
        self.assertEqual(self.on_the_website("Not on Friday"), ["dot"])
        # The same words in the group, later: Kim may be the one who is asked, and the house keeps out of it.
        self.minutes_pass(11)
        says = self.says_in_the_group
        says("hey the bins are full")
        says("do we have pizza on Friday")
        says("Ada, are you there?", ADA, "Yes.")


    def test_a_dinner_is_changed_when_the_house_is_told_to_and_whoever_plans_the_meals_says_so(self):
        """On the website a dinner is changed at once. A question, a workout, two days and the laundry are no dinner."""
        today = datetime.date.today()
        monday = today - datetime.timedelta(days=today.weekday())
        day, next_day = f"{today:%A}", f"{today + datetime.timedelta(days=1):%A}"
        dinners = "\n".join(f"| {monday + datetime.timedelta(days=i):%a %m-%d} | Any | Stew | ~30 min |" for i in range(7))
        table = f"| Day | Slot type | Dinner | Prep |\n|-----|-----------|--------|------|\n{dinners}\n"
        (self.root / "plans").mkdir(exist_ok=True)
        plan = self.root / f"plans/{monday:%G-W%V}-family-plan.md"
        plan.write_text(f"# Family week\n\n**Week of Monday {monday:%B} {monday.day}, {monday.year}**\n\n## 1. Dinners\n\n{table}")
        as_it_was = plan.read_text()
        self.open_the_house()

        self.claude_will_say("Stew, as it says.")
        for asked in (
            f"hey do we have pizza on {day}?",  # it was written into the plan as the dinner "we have pizza"
            f"do we have pizza on {day}",  # as on a phone
            f"we have pizza on {day}",  # a report
            f"don't make {day} pizza",
            f"change {day}'s workout to yoga",  # it was the dinner "yoga"
            f"make {day} the same as {next_day}",  # it was the dinner "same as"
            f"do the laundry on {day}",  # it was the dinner "laundry"
            f"we are going to the lake on {day}",
            f"have grandma over on {day}",
            f"set {day}'s dinner to something without pork",  # only a helper finds that
        ):
            self.asks_on_the_website(asked)
            self.assertEqual(plan.read_text(), as_it_was, asked)

        self.asks_on_the_website(f"make {day} tacos")
        self.assertIn(f"| {today:%a %m-%d} | Any | tacos |", plan.read_text())
        # A dish and no meal in the words: it was the cook who said so, and whoever plans the meals where
        # the same change was asked for as "set Friday's dinner to tacos".
        self.assertEqual(self.on_the_website("Done"), ["ben"])
        self.asks_on_the_website(f"set {day}'s dinner to grandma's special")
        self.assertIn("| Any | grandma's special |", plan.read_text(), "whatever they call the dinner is it")
        # Called out to everybody the words elect a round and no one helper. The change is one all the
        # same, and whoever plans the meals says so: not whoever speaks for the house, and not each of them.
        said_so_far = self.on_the_website("")
        how = self.asks_on_the_website(f"team, set {day}'s dinner to pasta")
        self.assertIn("rule=collective", how, "the control: these words call a round of everybody")
        self.assertIn(f"| {today:%a %m-%d} | Any | pasta |", plan.read_text())
        self.assertEqual(self.on_the_website(""), said_so_far + ["ben"])


class ChatOnTheWebsite(HouseTest):
    def test_whoever_asks_there_hears_there_how_it_went(self):
        website = Website(self.root)
        self.addCleanup(website.close)
        self.env["CASA_GATEWAY_URL"] = website.url
        website.refuses = True
        self.open_the_house("listen")
        (self.dir / "takes").write_text("45")
        # The website makes a task of what Sam writes to Ada. The answer is its own matter.
        chat = {"channel": "web-1:1", "chat": "sam__ada", "requester": "Sam", "persona": "ada"}
        tags = [f"--tag=casa:{what}={value}" for what, value in chat.items()]
        tacos = 'RUN: casa-wg add "Change Friday to tacos" --id tacos --assign Ben'
        chat = self.add("tacos instead?", "--assign", "Ada", "--tag=casa-chat", *tags, "-d", tacos)
        self.until("Ben is at it", lambda: self.status("tacos") == "in-progress")
        self.a_round_later()
        website.refuses = False
        self.until_done(chat, "tacos", seconds=120)
        said = lambda: [(note["thread"], note["text"]) for note in website.notes]
        started, done = "Ben is on it 🍲", "Done! Change Friday to tacos ✅"
        self.until("it is done", lambda: ("sam__ada", done) in said())
        self.assertEqual(said(), [("sam__ada", started), ("sam__ada", done)])
        self.assertEqual(self.telegram.to(SAM) + self.telegram.to(GROUP), [])


class TheScreenWhileTelegramIsAway(HouseTest):
    """Who writes on the website reads the answer there. Telegram has it only for the phones."""

    def rows(self, name):
        file = self.root / f".casa/{name}.jsonl"
        return [json.loads(row) for row in file.read_text().splitlines()] if file.exists() else []

    def reads(self, text, takes=0, again=False):
        """What Sam reads there when he writes this, and whether it is proven to be on the phones.
        Claude needs `takes` seconds for the answer, and nobody waits much longer than that."""
        turn = f"web-turn-{uuid.uuid4()}"
        (self.dir / "answering-takes").write_text(str(takes))
        start = time.monotonic()
        said = self.asks_on_the_website(text, turn=turn)
        self.assertLess(time.monotonic() - start, takes + 20, text)
        # The website takes these words for a line that nobody answered.
        self.assertNotRegex(said, "glitched|timed-out|sessionless")
        if again:
            self.asks_on_the_website(text, turn=turn)
        on_the_phones = {receipt["feedId"]: receipt["status"] for receipt in self.rows("relay-receipts")}
        # A computer that has a lot to do says first that it is coming.
        rows = [(row, on_the_phones.get(id)) for id, row in enumerate(self.rows("group-feed"), 1)]
        coming = "On it \u2014 one sec"
        return [(row["text"], there) for row, there in rows
                if row["turnId"] == turn and not row["text"].startswith(coming)]

    def on_the_list(self):
        week = f"{datetime.date.today():%G-W%V}"
        return [row["text"] for row in json.loads((self.root / f".casa/shopping/{week}.json").read_text())["added"]]

    def is_answered_there(self):
        self.claude_will_say("Pasta tonight.")
        pasta = ("Pasta tonight.", "unproven")
        with self.subTest("an answer"):
            self.assertEqual(self.reads("what's for dinner tonight?"), [pasta])
        with self.subTest("an answer that takes a while"):
            self.assertEqual(self.reads("any idea for dinner on Friday?", takes=6).count(pasta), 1)
        with self.subTest("a change that is made at once"):
            done = ("Done \u2014 oat milk on the shopping list \U0001f6d2", "unproven")
            self.assertEqual(self.reads("add oat milk to the shopping list", again=True), [done])
            self.assertEqual(self.on_the_list(), ["oat milk"])
        with self.subTest("a round of everybody"):
            self.assertIn(pasta, self.reads("what do you all think about pizza?"))
        self.assertEqual(self.telegram.sent, [])

    def is_on_both_again(self):
        answer = "Fish on Monday."
        self.claude_will_say(answer)
        self.assertEqual(self.reads("any idea for dinner on Monday?"), [(answer, "delivered")])
        self.assertEqual([m.text for m in self.telegram.to(GROUP)], [answer])

    def test_it_refuses_everything(self):
        self.telegram.refuses = (400, "Bad Request: chat not found")
        self.is_answered_there()
        self.telegram.refuses = None
        self.is_on_both_again()

    def test_it_never_says_a_word(self):
        self.telegram.silent = True
        self.is_answered_there()
        self.telegram.silent = False
        self.is_on_both_again()
