"""When Claude cannot be reached, a helper dies, or a piece of work cannot be done."""
import json
import time

from house import BEN, GROUP, SAM, HouseTest


class Trouble(HouseTest):
    def setUp(self):
        super().setUp()
        self.keeper = self.open_the_house()
        self.no_claude = self.dir / "no-claude"

    def test_the_sign_in_is_lost(self):
        self.no_claude.write_text("Login expired · Run /login to sign in again")
        tasks = {self.add("Plan the picnic"), self.add("Find a cake")}
        waiting = lambda: self.state("reach-claude").get("waiting", {})
        self.until("both wait", lambda: {*waiting()} == tasks)
        self.until("the owner is told", lambda: self.telegram.to(SAM))
        self.a_round_later()
        self.assertEqual([m.chat for m in self.telegram.sent], [SAM], "in private, and once")

        self.no_claude.unlink()
        self.hurry("reach-claude")
        self.until_done(*tasks)
        self.until("the owner hears that it is over", lambda: len(self.telegram.to(SAM)) == 2)
        self.assertEqual(waiting(), {})

    def test_somebody_asks_while_nobody_is_signed_in(self):
        (self.dir / "refuses").touch()
        self.claude_will_say("Not logged in · Please run /login")
        self.start("telegram", "listen")
        self.telegram.writes(SAM, BEN, "Any idea for a quick dinner?")
        told = self.until("both are told", lambda: self.telegram.to(SAM)[1:] and self.telegram.to(SAM))
        note, answer = sorted(told, key=lambda m: "I can't answer" in m.text)  # either may come first
        self.assertIn("I can't answer right now. The house is not signed in to Claude.", answer.text)
        self.assertEqual(answer.bot, BEN)
        self.assertIn("sign in", note.text)
        self.assertIn("not signed in", self.casa("keeper", "status").stdout)

        (self.dir / "refuses").unlink()
        self.claude_will_say("Pasta with lemons.")
        self.telegram.writes(SAM, BEN, "And now?")
        self.until("the owner hears that it is over", lambda: len(self.telegram.to(SAM)) == 4)
        self.assertIn("Pasta", " ".join(m.text for m in self.telegram.to(SAM)[2:]))
        self.assertEqual(self.casa("keeper", "status").stdout, "All is well.\n")

    def test_somebody_asks_and_the_claude_program_is_too_old(self):
        (self.dir / "too-old").write_text("--tools\n")
        self.start("telegram", "listen")
        self.telegram.writes(SAM, BEN, "Any idea for a quick dinner?")
        [answer] = self.until("Ben says why", lambda: self.telegram.to(SAM))
        self.assertEqual(
            answer.text,
            "Sorry, I can't answer that. The Claude program on the house computer is too old for it."
            " Whoever looks after the house can update it.",
        )
        self.assertEqual(len(self.told("chat")), 1, "it is not asked again with everything allowed")
        self.assertIn("Error: The Claude program on this computer is too old.", self.casa("try-model").stderr)

    def test_the_connection_drops_for_a_moment(self):
        self.no_claude.write_text("API Error: Unable to connect to API (ENOTFOUND)")
        task = self.add("Book the ferry")
        self.until("somebody tries", lambda: self.told(task))
        time.sleep(3)
        self.no_claude.unlink()
        self.until_done(task)
        self.assertFalse(self.task(task).get("retry_count"), "for WG it never failed")
        self.assertEqual(self.telegram.sent, [])

    def test_a_helper_dies_half_way(self):
        line = f"test -f {self.dir}/second || {{ touch {self.dir}/second; sleep 300; }}"
        task = self.add("Write the menu", "-d", f"RUN: {line}")
        self.until("the helper is at it", (self.dir / "second").exists)
        for pid, _ in self.programs("casa-wg helper") + self.programs("e2e/claude") + self.programs("sleep 300"):
            self.kill(pid)
        tries = lambda: self.state("broke-off").get(task, {})
        self.until("it is planned again", lambda: tries().get("next"))
        self.hurry("broke-off", task)
        self.until_done(task)
        self.until("and forgotten", lambda: not tries())
        self.assertEqual(self.telegram.sent, [], "nobody has to know")

    def test_a_helper_says_that_it_cannot_be_done(self):
        why = "The ferry does not run in winter."
        task = self.add("Book the ferry", "-d", f'RUN: wg fail $WG_TASK_ID --reason "{why}"')
        [message] = self.until("the owner is told", lambda: self.telegram.to(SAM))
        self.assertIn(why, message.text)
        self.a_round_later()
        self.assertEqual((self.status(task), len(self.told(task))), ("failed", 1))
        self.assertEqual(len(self.telegram.to(SAM)), 1)
        self.wg("retry", task)
        self.until("somebody started it again by hand", lambda: len(self.told(task)) == 2)
        self.assertEqual(self.telegram.to(GROUP), [])

    def test_a_house_with_the_task_list_of_an_older_casa(self):
        self.until_done(self.add("Say hello"))
        self.keeper.terminate()
        self.keeper.wait()
        self.casa("engine", "stop")
        (self.root / ".wg/casa/moved-in").unlink()
        tasks = lambda: sorted(task["id"] for task in json.loads(self.wg("--json", "list").stdout))
        before = tasks()
        for program in (("engine", "start"), ("keeper", "run"), ("add", "One more")):
            refused = self.casa(*program)
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("casa migrate", refused.stderr)
        self.assertFalse(self.is_up())
        self.assertEqual(tasks(), before, "and nothing was added to that list")
