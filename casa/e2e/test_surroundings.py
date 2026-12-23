"""What a family can choose around the helpers: the model they think with, and the clock."""
import json

from house import HERE, HouseTest

AT_HOME = """
[models.default]
model = "claude:ollama:qwen3.5:35b"

[[llm_endpoints.endpoints]]
name = "ollama"
provider = "ollama"
url = "http://10.0.0.7:11434"
"""


class Surroundings(HouseTest):
    def how_it_is_started(self, title, details=""):
        task = self.add(title, "-d", details)
        self.until_done(task)
        [how] = self.told(task, how=True)
        return how

    def test_another_model_and_back_to_claude(self):
        settings = self.root / ".wg/config.toml"
        claude = settings.read_text()
        settings.write_text(claude + AT_HOME)
        self.open_the_house()
        how = self.how_it_is_started("Say hello")
        self.assertIn("ANTHROPIC_BASE_URL=http://10.0.0.7:11434\n", how)
        self.assertIn("ANTHROPIC_DEFAULT_SONNET_MODEL=qwen3.5:35b\n", how)
        self.assertIn("--model sonnet", how, "one of the names that mean this model now")
        self.assertIn("ANTHROPIC_API_KEY=\n", how)
        self.assertNotIn("a made-up sign-in", how, "that is between the family and Anthropic")
        self.assertNotIn("CLAUDE_CODE_SIMPLE", how, "a helper needs all its tools")

        self.claude_will_say("Yes!")
        self.asks_on_the_website("Ada, are you there?", "--owner", "ada")
        [how] = self.told("chat", how=True)
        self.assertIn("ANTHROPIC_BASE_URL=http://10.0.0.7:11434\n", how)
        self.assertIn("--tools ''", how, "and an answer none, whoever thinks of it")

        settings.write_text(claude)
        # The keeper starts them again. It has been running since the family had the other model.
        for pid, _ in self.programs("service supervise") + self.programs("service daemon"):
            self.kill(pid)
        how = self.how_it_is_started("Say hello again")
        self.assertNotIn("ANTHROPIC_", how)
        self.assertIn("CLAUDE_CODE_OAUTH_TOKEN=a made-up sign-in\n", how)
        self.assertIn("--model opus", how)

    def test_a_new_sign_in_counts_at_once(self):
        # Whoever started the house may have one of their own around.
        self.env["ANTHROPIC_API_KEY"] = "somebody's key"
        self.open_the_house()
        how = self.how_it_is_started("Say hello")
        self.assertIn("CLAUDE_CODE_OAUTH_TOKEN=a made-up sign-in\n", how)
        self.assertNotIn("somebody's key", how, "Claude would use that one")

        settings = self.root / ".wg/config.toml"
        settings.write_text(settings.read_text().replace("a made-up sign-in", "a new sign-in"))
        how = self.how_it_is_started("Say hello again")
        self.assertIn("CLAUDE_CODE_OAUTH_TOKEN=a new sign-in\n", how)

    def test_a_model_that_casa_cannot_use(self):
        with open(self.root / ".wg/config.toml", "a") as settings:
            settings.write('[models.default]\nmodel = "claude:openrouter:some/model"\n')
        refused = self.casa("engine", "start")
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("OpenRouter needs a key", refused.stderr)
        self.start("keeper", "run")
        self.until("the keeper says so", lambda: self.state("keeper").get("problems"))
        self.assertIn("OpenRouter needs a key", self.casa("keeper", "status").stdout)

    def test_the_website_asks_claude_the_same_way(self):
        self.claude_will_say("Why did the egg hide?")
        # It says itself what Claude may do for that.
        nothing = ("--tools", "", "--strict-mcp-config", "--permission-mode", "default")
        env = {"CLAUDE_CODE_DISABLE_ATTACHMENTS": "1"}
        said = self.casa("claude", "--print", "--output-format", "json", "--model", "haiku", *nothing, **env)
        self.assertEqual(json.loads(said.stdout)["result"], "Why did the egg hide?")

    def test_the_claude_program_that_the_house_was_given(self):
        # Another one is on the PATH all the same.
        given = self.dir / "which-they-chose"
        given.write_text(f'#!/bin/sh\necho "$1" >> "$E2E/given"\nexec "{HERE}/claude" "$@"\n')
        given.chmod(0o755)
        self.env["CASA_CLAUDE_BIN"] = str(given)
        self.assertIn("Claude works", self.casa("try-model").stdout)
        self.casa("claude", "--version")
        self.open_the_house()
        self.until_done(self.add("Say hello"))
        self.assertEqual((self.dir / "given").read_text().split(), ["--print", "--version", "--print"])

    def test_whether_a_model_can_work(self):
        self.assertIn("Claude works", self.casa("try-model").stdout)
        [how] = self.told("chat", how=True)
        self.assertIn("--tools default --permission-mode bypassPermissions ", how, "as a helper does")
        self.claude_will_say("I am a model and have no hands.")
        self.assertIn("can't use the tools", self.casa("try-model").stderr)
        self.claude_will_say("API Error: 402 This requires more credits.")
        (self.dir / "refuses").touch()
        self.assertIn("has reached its limit", self.casa("try-model").stderr)

    def test_the_familys_clock(self):
        household = self.root / "household.toml"
        theirs = 'name = "The Larks"\ntimezone = "Pacific/Auckland"'
        household.write_text(household.read_text().replace('name = "The Larks"', theirs))
        self.open_the_house()
        how = self.how_it_is_started("Look at the clock", "RUN: date +%Z")
        self.assertIn("TZ=Pacific/Auckland\n", how)
        self.assertRegex(how, r"NZ[DS]T")
