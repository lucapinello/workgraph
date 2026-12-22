# casa-wg

Casa is a home for a family's week, and it runs on [WG](https://github.com/graphwork/wg). WG knows
tasks, helpers and people. What a house needs besides is here, in a program of its own: the Telegram
side, who answers, the rules for the words, the regular jobs, reminders, questions to people and what
becomes of their answers, and a keeper that sees to it that all of this goes on.

**WG stays as it was released.** Outside of this folder nothing differs from the release that this
branch is made from; the only file besides is the workflow `casa-engine.yml`. `release.sh` checks it.
What WG itself should be able to do is proposed to its author. `casa-wg` reads the task list through
WG's library and changes it through the `wg` program.

| | |
|---|---|
| `src/house/` | the keeper, the regular jobs, how a helper is started, and what happens when one breaks off |
| `src/notify/`, `src/casa/`, `src/commands/` | what goes to Telegram, and what comes from there |
| `e2e/` | made-up houses that really run, with a pretend Telegram and a stand-in for Claude |

```bash
cargo test --locked
cargo build && python3 -m unittest discover e2e   # about 12 minutes; the released `wg` must be on the PATH
./release.sh                                      # the archive that `casa install-wg` installs
./try-archive.sh                                  # both tests again, on the two programs out of that archive
```

How an engine gets to the houses is written at the top of the workflow `casa-engine.yml`: it builds for
four kinds of computer, each archive is tried on its own kind, and `may-publish.sh` says whether all
four may be published.

**A newer WG:** merge its tag into this branch, then run both tests. `casa-wg` works only with the
`wg` it was made with and says so at the start.
