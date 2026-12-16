"""The program that keeps a house running."""
from house import HouseTest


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
        self.until("it is back after a stop", self.is_up)
        for pid, _ in self.programs("service"):
            self.kill(pid)
        self.assertFalse(self.is_up())
        self.until("it is back after a crash", self.is_up)

    def test_a_mistake_in_the_jobs_is_said_right_away(self):
        (self.root / "jobs.toml").write_text("job = [{ id = 'x' }]\n")
        refused = self.keeper("start", *self.log)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("mistake", refused.stderr)
        self.assertEqual(self.programs("keeper"), [])
