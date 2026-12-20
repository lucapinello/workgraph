"""The regular jobs of a house: commands, and plans with a step for each helper."""
import fcntl
import re
from concurrent.futures import ThreadPoolExecutor

from house import SAM, HouseTest


class Commands(HouseTest):
    jobs = """
[[job]]
id = "hello"
title = "Say hello"
at = "20:00"
run = "echo hello; wg --version; casa-wg --version"
late_ok_hours = 3

[[job]]
id = "broken"
title = "A broken thing"
at = "20:00"
run = "echo could not find the list >&2; exit 4"
late_ok_hours = 3
"""

    def test_a_command_runs_and_its_output_is_kept(self):
        self.open_the_house()
        self.until("the house knows its jobs", lambda: len(self.state("jobs")) == 2)
        self.assertEqual([j["last"] for j in self.state("jobs").values()], ["never"] * 2)
        [task] = self.run_job("hello")
        self.until_done(task)
        self.assertIn("hello\nwg ", (self.root / f".wg/casa/reports/{task}.md").read_text())
        self.until("it counts as done", lambda: self.state("jobs")["hello"]["last"] == "done")

    def test_a_broken_one_is_tried_again_and_then_the_owner_hears_about_it_once(self):
        self.open_the_house()
        [task] = self.run_job("broken")

        def tried(times):
            so_far = self.state("broke-off").get(task, {})
            return so_far.get("used") == times and (so_far.get("next") or so_far.get("over"))

        self.until("it is planned again", lambda: tried(0))
        for times in (1, 2, 3):
            self.hurry("broke-off", task)
            self.until(f"attempt {times}", lambda: tried(times), 80)
        self.until("it counts as failed", lambda: self.state("jobs")["broken"]["last"] == "failed")
        self.assertIn("could not find the list", self.state("jobs")["broken"]["note"])
        self.until("the owner is told", lambda: self.telegram.to(SAM))
        self.a_round_later()
        self.assertEqual([m.chat for m in self.telegram.sent], [SAM], "in private, and once")


class Plan(HouseTest):
    jobs = '''
[[job]]
id = "plan"
title = "Next week"
at = "15:00"
unless = "test -f planned"
late_ok_hours = 40

[[job.step]]
id = "dinners"
whose = "meal-planning"
title = "Choose the dinners"
details = """For {{family}}, {{next_monday}}.
{{meal_rules}}
RUN: sleep 6"""

[[job.step]]
id = "training"
whose = "workouts"
title = "Plan the training"
details = "Nobody in this house does that, so it falls to {{workouts}}."

[[job.step]]
id = "yoga"
whose = "workouts"
optional = true
title = "Plan the yoga"
details = "Nobody does that here."

[[job.step]]
id = "together"
whose = "coordination"
title = "Put the plan together"
details = """The dinners are from {{meal-planning}}.
RUN: test -f second && touch planned; touch second"""
after = ["dinners", "training", "yoga"]
'''

    def last(self):
        return self.state("jobs").get("plan", {}).get("last")

    def test_every_helper_gets_a_step(self):
        self.open_the_house()
        dinners, training, together = tasks = self.run_job("plan")  # nobody does the yoga
        self.until("somebody starts", lambda: self.status(dinners) == "in-progress")
        self.assertIn("right now", self.casa("jobs", "run", "plan").stderr)
        self.assertEqual(self.status(together), "open", "the last step waits for the others")
        self.until_done(together)
        ada, ben = self.helper("ada"), self.helper("ben")
        self.assertEqual([self.task(t)["agent"] for t in tasks], [ben, ada, ada])

        [told] = self.told(dinners)
        self.assertIn("For Sam, Kim, Monday ", told)
        self.assertIn("- No fish two nights running.", told)
        self.assertNotIn("{{", told)
        [told] = self.told(together)
        self.assertIn("The dinners are from Ben.", told)
        self.assertIn("Done before this: Choose the dinners", told)
        self.assertIn("Done before this: Plan the training", told)

        # Each of them says it is done, but the plan is not there.
        [message] = self.until("the owner hears that", lambda: self.telegram.to(SAM))
        self.assertIn("the result is not there", message.text)
        tasks = self.run_job("plan")
        self.until("the second attempt works out", lambda: self.last() == "done", 120)
        self.assertEqual(self.status(*tasks), ["done"] * 3)

    def test_asked_for_twice_in_one_moment_it_is_begun_anew_each_time(self):
        # Nobody works here, so it only shows which steps a run was given.
        for _ in range(8):
            one, other = self.run_job("plan"), self.run_job("plan")
            self.assertFalse(set(one) & set(other), "the second run was handed the steps of the first")
            self.assertEqual(self.status(*one), ["abandoned"] * 3)
            self.assertEqual(self.status(*other), ["open"] * 3)
            if re.search(r"-\d{6}-\d+-", other[0]):
                return
        self.skipTest("no two runs fell into the same second on this computer")

    def test_asked_for_by_two_at_once_one_run_is_left(self):
        with ThreadPoolExecutor() as both:
            one, other = both.map(self.run_job, ["plan", "plan"])
        self.assertFalse(set(one) & set(other))
        self.assertEqual(sorted(self.status(*one, *other)), ["abandoned"] * 3 + ["open"] * 3)
        self.assertEqual(len(set(self.status(*one))), 1, "a run is given up as a whole")
        left = one if self.status(*one) == ["open"] * 3 else other
        self.assertEqual(sorted(self.state("jobs")["plan"]["tasks"]), sorted(left), "and the house knows which one is left")

    def test_a_run_is_not_judged_while_somebody_starts_the_job_by_hand(self):
        """`casa jobs run` gives the run before up first. Then all of it is over, and the keeper comes
        as soon as the task list changes: it told the owner that the job had not worked."""
        tasks = self.run_job("plan")  # nobody is at work: the house is not open yet
        with open(self.root / ".wg/casa/run-a-job.lock", "w") as by_hand:
            fcntl.flock(by_hand, fcntl.LOCK_EX)  # as `casa jobs run` holds it
            for task in tasks:
                self.assertEqual(self.wg("abandon", task).returncode, 0)
            self.open_the_house()
            self.a_round_later()
            self.assertEqual(self.last(), "running", "judged in the middle of it")
            self.assertEqual(self.telegram.to(SAM), [], "and the owner heard that it had not worked")
        self.until("afterwards the keeper looks as ever", lambda: self.last() == "failed")
        self.until("and says so", lambda: self.telegram.to(SAM))

    def test_a_new_run_takes_the_place_of_one_that_got_stuck(self):
        (self.root / "second").touch()
        # Given up before anybody is at work. With the house open, the helper was sometimes done with
        # the step first, and then nothing was stuck.
        dinners, training, together = self.run_job("plan")
        self.assertEqual(self.wg("abandon", training).returncode, 0)
        self.open_the_house()
        self.until_done(dinners)
        self.a_round_later()
        self.assertEqual(self.status(together), "open", "it waits for what never comes")
        self.run_job("plan")
        self.assertEqual(self.status(together), "abandoned")
        self.until("the new one works out", lambda: self.last() == "done", 120)
