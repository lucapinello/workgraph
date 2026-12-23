"""A made-up family on WG as released, with casa-wg on top: what the tests in this folder run in.

    cd casa && cargo build
    python3 -m unittest discover e2e              everything
    python3 -m unittest discover e2e -k keeper    what has "keeper" in its name

They use the `wg` on the PATH, which must be the release this layer is made for. Nothing here can
reach a real house, Telegram or Claude: every house is a new folder with a home of its own, Telegram
is a small server in this process, and Claude is the script next to this file.
"""
import atexit
import datetime
import functools
import json
import os
import re
import shutil
import signal
import subprocess
import tempfile
import time
import unittest
import uuid
from pathlib import Path

from telegram import Telegram

HERE = Path(__file__).resolve().parent
CASA_WG = Path(os.environ.get("CASA_WG_BIN", HERE.parent / "target/debug/casa-wg")).resolve()
WG = Path(shutil.which("wg") or "/no/wg/on/the/PATH")

SAM, KIM = "5550001", "5550009"  # the family; Kim has not joined on Telegram yet
GROUP = "-1009"
ADA, BEN = "111", "222"  # the helpers' bots

HOUSEHOLD = """
[household]
name = "The Larks"
members = ["Sam", "Kim"]
[household.meal_planning]
notes = "No fish two nights running."

[[agent]]
id = "ada"
name = "Ada"
emoji = "🗓"
domains = ["coordination", "calendar"]

[[agent]]
id = "ben"
name = "Ben"
emoji = "🍲"
domains = ["meals"]
"""

SETTINGS = """
[dispatcher]
model = "claude:opus"
max_agents = 3
poll_interval = 2

[auth]
claude_code_oauth_token = "a made-up sign-in"
"""

BOT = """
[telegram.bots.{name}]
bot_token = "{id}:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
chat_id = "{group}"
agent_id = "{name}"
username = "bot{id}"
"""

PLAN = """# Family week

**Week of Monday {monday:%B} {monday.day}, {monday.year}**

## 3. The week at a glance

| Day | Time | What's on | Source |
|---|---|---|---|
| {at:%A} {at:%m-%d} | {at:%H:%M} | {event} | Ada |
"""

PERSON = """
id: human-{name}
role_id: person
tradeoff_id: person
name: {Name}
performance:
  task_count: 0
  avg_score: null
executor: telegram
"""


def run(args, env, cwd, seconds=120):
    return subprocess.run(
        [str(a) for a in args],
        env=env,
        cwd=cwd,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=seconds,
    )


def surroundings(folder):
    """Only what a house needs, and nothing of whoever runs the tests."""
    path = [HERE, CASA_WG.parent, WG.parent, "/usr/bin", "/bin", "/usr/sbin"]
    path = ":".join(map(str, path))
    return {"HOME": f"{folder}/home", "PATH": path, "TMPDIR": str(folder), "E2E": str(folder)}


def new_folder():
    # Short, because WG talks to itself through a file in there whose path may not be long.
    folder = Path(tempfile.mkdtemp(prefix="cl")).resolve()
    atexit.register(shutil.rmtree, folder, ignore_errors=True)
    return folder


@functools.lru_cache
def the_larks():
    """The house that every test gets a copy of."""
    wanted = re.search(r'^version = "(.*)"', (HERE.parents[1] / "Cargo.toml").read_text(), re.M)
    folder = new_folder()
    env, root = surroundings(folder), folder / "house"
    root.mkdir()
    (folder / "home").mkdir()
    (folder / "told").mkdir()

    def wg(*args):
        done = run([WG, *args], env, root)
        if done.returncode:
            raise RuntimeError(f"wg {' '.join(args)}: {done.stderr or done.stdout}")
        return done.stdout

    if wg("--version").split() != ["wg", wanted[1]]:
        raise RuntimeError(f"these tests need wg {wanted[1]} on the PATH")
    wg("init")
    wg("tradeoff", "add", "Asks first", "--accept", "Ask before acting", "--reject", "Make things up")
    tradeoff = named(wg("--json", "tradeoff", "list"), "Asks first")
    for helper, work in (("ada", "coordination"), ("ben", "meals")):
        a_helper(wg, helper, work, tradeoff)

    inside = root / ".wg"
    bots = [BOT.format(name=n, id=i, group=GROUP) for n, i in (("ada", ADA), ("ben", BEN))]
    people = ["bindings:"]
    for name, chat, joined in (("sam", SAM, "true"), ("kim", KIM, "false")):
        person = PERSON.format(name=name, Name=name.title())
        (inside / f"agency/cache/agents/human-{name}.yaml").write_text(person)
        people += [f"- telegram_user: '{chat}'", f"  agent_id: human-{name}", f"  confirmed: {joined}"]
        people += [f"  name: {name.title()}", "  bot_id: ben", "  created_at: '2026-01-01T09:00:00Z'"]
    (inside / "agency/bindings").mkdir(parents=True, exist_ok=True)
    (inside / "agency/bindings/telegram.yaml").write_text("\n".join(people) + "\n")
    (inside / "notify.toml").write_text("".join(bots))
    (inside / "config.toml").write_text(SETTINGS)
    (root / "household.toml").write_text(HOUSEHOLD)
    return folder


def named(rows, name):
    [row] = [r for r in json.loads(rows) if r["name"] == name]
    return row["id"]


def a_helper(wg, name, work, tradeoff):
    """A helper as WG knows one: what it is for, who it is, and a memory of its own."""
    role = f"Helper for {work}"
    about = f"{name.title()} looks after the {work} of this family."
    wg("role", "add", role, "--outcome", f"The {work} are in order.", "-d", about)
    role = named(wg("--json", "role", "list"), role)
    wg("agent", "create", name, "--role", role, "--tradeoff", tradeoff)
    wg("session", "new", name, "--label", f"memory: {name}")
    wg("agent", "session", named(wg("--json", "agent", "list"), name), "--session", name)


class HouseTest(unittest.TestCase):
    """A test that has the whole house to itself."""

    jobs = ""  # its regular jobs

    def setUp(self):
        self.dir = new_folder()
        shutil.copytree(the_larks(), self.dir, dirs_exist_ok=True, symlinks=True)
        self.root = self.dir / "house"
        self.telegram = Telegram()
        self.env = {**surroundings(self.dir), "WG_TELEGRAM_API_BASE": self.telegram.url}
        self.env["CASA_GATEWAY_URL"] = "http://127.0.0.1:1"  # no website, and surely not a real one
        jobs = self.jobs or "job = []"
        (self.root / "jobs.toml").write_text(f'on_answer = "Make it so."\n{jobs}\n')
        self.addCleanup(self.clear_away)

    def tearDown(self):
        """Words from outside can be in what an answer is made from, so Claude may do no more for it
        than it needs to."""
        for told in (self.dir / "told").glob("chat.*[0-9]"):
            asked, how = told.read_text(), told.with_name(f"{told.name}.how").read_text()
            if asked.startswith("Read the file "):
                continue  # whether a model can do the work of a helper
            allowed = ["--tools '' --strict-mcp-config --permission-mode default "]
            allowed += ["CLAUDE_CODE_DISABLE_ATTACHMENTS=1\n"]
            if photos := re.findall("^Attached photo: @(.*)/(.*)$", asked, re.M):
                [folder], names = {folder for folder, _ in photos}, [name for _, name in photos]
                allowed = ["--tools Read --strict-mcp-config --restricted --permission-mode default "]
                allowed += [f"folder: {folder}\n", f"in it: {' '.join(names)}\n"]
            for this in allowed:
                self.assertIn(this, how, f"Claude was asked:\n{asked}")
            self.assertNotIn("bypassPermissions", how, f"Claude was asked:\n{asked}")

    def clear_away(self):
        for _ in range(3):
            for pid, _ in self.programs():
                self.kill(pid)
        self.telegram.close()

    # ── what one can do in the house ──

    def casa(self, *args, **env):
        return run([CASA_WG, "--dir", self.root / ".wg", *args], {**self.env, **env}, self.root)

    def asks_on_the_website(self, text, *how, who="Sam", turn=None):
        """Sam writes into the family's chat there, and the gateway hands it over like this. With the
        `turn` of an earlier line it tries that one again."""
        turn = turn or f"web-turn-{uuid.uuid4()}"
        said = ("--sender", who, "--message", text, "--default-owner", "ada", *how)
        ids = {"WG_TURN_ID": turn, "WG_ATTEMPT_ID": f"attempt-{uuid.uuid4()}"}
        done = self.casa("telegram", "web-inbound", *said, **ids)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout

    def claude_will_say(self, text):
        """What it answers in a chat from now on."""
        (self.dir / "claude-says").write_text(json.dumps(text))

    def says_in_the_group(self, text, by=None, answer="I heard that."):
        """Sam writes in the group, where Kim reads it too. `by` is the bot that has to answer."""
        answers = lambda: [(m.bot, m.text) for m in self.telegram.to(GROUP)]
        expected = [*answers(), (by, answer)]
        self.claude_will_say(answer)
        self.telegram.writes(SAM, ADA, text, group=GROUP)
        if by:
            self.until(text, lambda: answers() == expected)

    def minutes_pass(self, minutes):
        """As far as the house can tell: whatever was said in the group was said that much earlier."""
        feed = self.root / ".casa/group-feed.jsonl"

        def said():
            rows = [json.loads(row) for row in feed.read_text().splitlines()] if feed.exists() else []
            return rows if rows and rows[-1].get("agentId") else None

        rows = self.until("a helper has the last word there", said)
        for row in rows:
            row["ts"] -= minutes * 60_000
        feed.write_text("".join(json.dumps(row) + "\n" for row in rows))

    def wg(self, *args):
        return run([WG, *args], self.env, self.root)

    def plan(self, at, event):
        """The plan of that week, with this one line in the calendar."""
        monday = at - datetime.timedelta(days=at.weekday())
        (self.root / "plans").mkdir(exist_ok=True)
        file = self.root / f"plans/{monday:%G-W%V}-family-plan.md"
        file.write_text(PLAN.format(monday=monday, at=at, event=event))

    def add(self, *args):
        done = self.casa("add", *args)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout.strip()

    def run_job(self, id):
        """Do a regular job now. Returns its tasks."""
        done = self.casa("jobs", "run", id)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout.split()

    def hurry(self, name, task=None):
        """The next attempt is due now, instead of in some minutes."""
        state = self.state(name)
        (state[task] if task else state)["next" if task else "next_try"] = "2026-01-01T00:00:00Z"
        (self.root / f".wg/casa/{name}.json").write_text(json.dumps(state))

    def start(self, *args):
        """Run `casa-wg <args>` in the background."""
        with open(self.dir / f"{args[0]}.log", "a") as log:
            args = [str(CASA_WG), "--dir", f"{self.root}/.wg", *args]
            program = subprocess.Popen(args, env=self.env, cwd=self.root, stdout=log, stderr=log)
        self.addCleanup(program.wait)
        self.addCleanup(program.terminate)
        return program

    def open_the_house(self, *listen):
        keeper = self.start("keeper", "run")
        if listen:
            self.start("telegram", "listen")
        self.until("the house is up", self.is_up)
        return keeper

    # ── what one can see ──

    def helper(self, name):
        return named(self.wg("--json", "agent", "list").stdout, name)

    def task(self, id):
        done = self.wg("--json", "show", id)
        return json.loads(done.stdout) if done.returncode == 0 else {}

    def status(self, *ids):
        found = [self.task(id).get("status") for id in ids]
        return found[0] if len(found) == 1 else found

    def is_up(self):
        return json.loads(self.wg("--json", "service", "status").stdout)["status"] == "running"

    def state(self, name):
        """What the layer remembers: .wg/casa/<name>.json"""
        try:
            return json.loads((self.root / f".wg/casa/{name}.json").read_text())
        except FileNotFoundError:
            return {}

    def newest(self):
        """What Sam read last."""
        got = self.telegram.to(SAM)
        return got[-1].text if got else ""

    def on_the_website(self, word):
        """The helpers who said this in the family's chat on the website."""
        pane = self.root / ".casa/group-feed.jsonl"
        lines = pane.read_text().splitlines() if pane.exists() else []
        return [m["agentId"] for m in map(json.loads, lines) if word in m["text"]]

    def told(self, task, how=False):
        """What each helper that worked on this task was told, or how it was started."""
        files = sorted((self.dir / "told").glob(f"{task}.*"), key=os.path.getmtime)
        return [f.read_text() for f in files if (f.suffix == ".how") == how]

    def programs(self, like=""):
        """This house's running programs, as (pid, command line), with whatever they started."""
        rows = run(["ps", "-axww", "-o", "pid=,ppid=,command="], self.env, "/").stdout.splitlines()
        rows = [r.split(None, 2) for r in rows]
        rows = [(int(r[0]), int(r[1]), r[2]) for r in rows if len(r) == 3]
        ours = {pid for pid, _, command in rows if str(self.dir) in command}
        while more := {pid for pid, parent, _ in rows if parent in ours} - ours:
            ours |= more
        return [(pid, command) for pid, _, command in rows if pid in ours and like in command]

    def kill(self, pid):
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    # ── waiting ──

    def until(self, what, look, seconds=60):
        """Wait for something to become true, and return it."""
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if seen := look():
                return seen
            time.sleep(0.5)
        files = [*self.dir.glob("*.log"), *self.root.glob(".wg/casa/*.json")]
        logs = [f"--- {f.name}\n{f.read_text()[-1500:]}" for f in files]
        return self.fail("\n".join([f"it never happened: {what}", *logs]))

    def until_done(self, *ids, seconds=90):
        self.until(f"done: {ids}", lambda: {*self._all(ids)} == {"done"}, seconds)

    def _all(self, ids):
        return [self.status(id) for id in ids]

    def a_round_later(self):
        """Long enough for the keeper to have looked again."""
        time.sleep(17)
