"""The program that keeps a house running."""
import json
import os
import shutil
import time

from house import HouseTest, run


class Keeper(HouseTest):
    def keeper(self, *args):
        return self.casa("keeper", *args)

    def setUp(self):
        super().setUp()
        self.log = ("--log", self.dir / "keeper.log")

    def running(self, what):
        return [pid for pid, _ in self.programs(f"{self.root}/.wg keeper {what}")]

    def test_it_starts_once_comes_back_and_stops_for_good(self):
        started = self.keeper("start", *self.log)
        self.assertEqual(started.returncode, 0, started.stderr)
        self.assertTrue(self.is_up(), "it starts WG too")
        self.assertEqual(self.keeper("status").stdout.strip(), "All is well.")
        first = self.running("run")
        self.assertEqual((len(first), len(self.running("watch"))), (1, 1))
        self.assertIn("already", self.keeper("start", *self.log).stdout)
        self.assertEqual(self.running("run"), first, "a second start changes nothing")

        self.kill(first[0])
        self.until("it comes back", lambda: self.running("run") not in ([], first))
        self.kill(self.running("watch")[0])
        self.assertEqual(self.keeper("start", *self.log).returncode, 0)
        self.assertEqual((len(self.running("run")), len(self.running("watch"))), (1, 1))

        self.assertEqual(self.keeper("stop").returncode, 0)
        self.assertEqual(self.casa("engine", "stop").returncode, 0, "WG cannot do this on a Mac")
        self.a_round_later()
        self.assertEqual((self.programs("keeper"), self.is_up()), ([], False))
        self.assertEqual(self.keeper("stop").returncode, 0, "stopping twice is fine")

    def test_wg_comes_back_however_it_went_away(self):
        self.open_the_house()
        self.casa("engine", "stop")
        self.until("it is back after a stop", lambda: self.programs("service daemon"))
        for pid, _ in self.programs("service"):
            self.kill(pid)
        self.assertEqual(self.programs("service"), [])
        self.until("it is back after a crash", lambda: self.programs("service daemon"))

    def test_a_restart_while_the_keeper_looks(self):
        self.open_the_house()
        end = time.monotonic() + 17  # it looks every 15 seconds
        while time.monotonic() < end:
            restarted = self.casa("engine", "restart")
            self.assertEqual(restarted.returncode, 0, restarted.stderr)
        self.assertNotIn("the engine:", (self.dir / "keeper.log").read_text())

    def test_after_a_power_cut(self):
        self.assertEqual(self.casa("engine", "start").returncode, 0)
        noted = self.root / ".wg/service/state.json"
        state = json.loads(noted.read_text())
        for role in ("service supervise", "service daemon"):
            for pid, _ in self.programs(role):
                self.kill(pid)
        noted.write_text(json.dumps({**state, "pid": os.getpid()}))
        self.assertTrue(self.is_up(), "WG takes us for its service")
        self.assertEqual(self.programs("service daemon"), [])
        self.open_the_house()
        self.until("it is really back", lambda: self.programs("service daemon"))

    def test_a_house_that_came_to_another_disk(self):
        git = ["git", "-C", self.root, "-c", "user.name=Sam", "-c", "user.email=sam@example.com"]
        run([*git, "init", "-q"], self.env, "/")
        run([*git, "commit", "-q", "--allow-empty", "-m", "Our house"], self.env, "/")
        started = self.casa("engine", "start")
        self.assertEqual(started.returncode, 0, started.stderr)
        self.casa("engine", "stop")
        note = self.root / ".git/wg-control-plane/identity.json"
        place = json.loads(note.read_text())
        note.write_text(json.dumps({**place, "device": 1, "inode": 1}))
        self.assertIn("identity_changed", self.wg("service", "start").stderr, "WG alone refuses")
        started = self.casa("engine", "start")
        self.assertEqual((started.returncode, self.is_up()), (0, True), started.stderr)
        self.assertEqual(json.loads(note.read_text()), place)

    def test_what_ended_long_ago_leaves_the_task_list(self):
        keeper = self.open_the_house()
        old, new = self.add("Say hello"), self.add("Say goodbye")
        self.until_done(old, new)
        keeper.terminate()
        keeper.wait()
        self.casa("engine", "stop")

        list = self.root / ".wg/graph.jsonl"
        rows = [json.loads(row) for row in list.read_text().splitlines()]
        for row in rows:
            if row.get("id") == old:
                row["completed_at"] = "2026-01-01T09:00:00Z"
        list.write_text("".join(json.dumps(row) + "\n" for row in rows))
        yesterday = {**self.state("keeper"), "tidied": "2026-01-08"}
        (self.root / ".wg/casa/keeper.json").write_text(json.dumps(yesterday))

        self.open_the_house()
        self.until("it is gone", lambda: not self.task(old))
        self.assertEqual(self.status(new), "done")

    def test_the_same_house_in_the_same_place_out_of_a_backup(self):
        """A backup has nothing of these, so WG counts the helpers from one again."""
        keeper = self.open_the_house()
        self.until_done(self.add("Say hello"))
        keeper.terminate()
        keeper.wait()
        self.casa("engine", "stop")
        for gone in ("service", "agents", "build-tmp", "build-targets"):
            shutil.rmtree(self.root / ".wg" / gone, ignore_errors=True)
        self.open_the_house()
        self.until_done(self.add("Say goodbye"))

    def test_a_mistake_in_the_jobs_is_said_right_away(self):
        (self.root / "jobs.toml").write_text("job = [{ id = 'x' }]\n")
        refused = self.keeper("start", *self.log)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("mistake", refused.stderr)
        self.assertEqual(self.programs("keeper"), [])
