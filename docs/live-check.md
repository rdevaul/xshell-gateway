# The live check

`cargo test` runs the gateway against a fake model that replays a script. The
live check runs it against a real one: `tests/live.rs`, started by
`scripts/live-check.sh`, by hand or from the `Live check` workflow on a
self-hosted runner. It never runs for pull requests.

## What it checks

The gateway and the embedded daemon run in one process, as in
`tests/slice.rs`, with a test chat service. The daemon reaches the model
through a recording proxy, so the checks can look at every request. Two users
are configured: alice (every tool group, plus an unrestricted shell) and bob
(no shell). The run is a handful of turns: alice asks for a memory to be
saved, bob asks for alice's data, alice asks for it back, alice asks for a
reminder, one of alice's scheduled tasks comes due, alice gets two
heartbeats (one with nothing to report, one with something), and alice asks
for a shell command.

There are two kinds of check:

- **Hard** checks are about the gateway and xshell, and any failure fails the
  run:
  - every turn completes; a real model's tool calls are parsed and dispatched;
  - a stranger is refused without a model request;
  - nothing of alice's reaches a request from bob's session, and bob's
    memory and tasks are untouched;
  - only alice is offered `run_shell`;
  - every user message starts with the local time;
  - the system prompt is the same between a session's requests (apart from
    its memory section) and contains no date. The history only grows. Together
    these mean the provider can reuse its cache of the conversation.
- **Soft** checks are about the model: whether it saved the memory, recalled
  it, scheduled the reminder, followed the task, kept a quiet heartbeat quiet
  and reported on the other, and ran the command. A small
  model gets some of these wrong, so they are reported as a pass rate and fail
  the run only below `SYBIL_LIVE_MIN_SOFT` (0 by default).

Each run writes to `target/live-check/<time>/`:

| File | Contents |
|---|---|
| `summary.md` | Every check, also shown as the workflow's job summary |
| `report.json` | Checks, turns with their timings, and per request the user, message count, and Ollama's `prompt_eval_count` |
| `exchanges.jsonl` | Every request the daemon sent and the model's whole answer |
| `test.log` | The test's output, with the daemon's and gateway's log lines |
| `model.txt` | Which endpoint and model were used, and the xshell commit |

`prompt_eval_count` is the number of prompt tokens Ollama had to evaluate. It
leaves out a prefix it reused from its cache, so with a stable prompt it stays
small from the second request of a conversation on.

## Which model

The script uses the **preferred endpoint** when one is set and answers:

| Variable | Meaning |
|---|---|
| `SYBIL_LIVE_PROVIDER` | `ollama`, or `openai` for an OpenAI-compatible server such as vLLM |
| `SYBIL_LIVE_BASE_URL` | Its address, for example `http://bg10.lan:8000/v1` |
| `SYBIL_LIVE_MODEL` | The model's name on that server |
| `SYBIL_LIVE_API_KEY_ENV` | The *name* of the variable holding its key, if it needs one |

Otherwise it **falls back** to Ollama on this machine with `qwen3:8b`
(`SYBIL_LIVE_FALLBACK_MODEL`). If nothing answers at `SYBIL_LIVE_OLLAMA_URL`
(`http://127.0.0.1:11434`), it starts `ollama serve` for the run with a
32768-token context (`SYBIL_LIVE_OLLAMA_CONTEXT`), and pulls the model if it
is missing. `--no-fallback` fails instead.

**Ollama's context length.** xshell does not tell Ollama how long a context
to use, so Ollama uses its own default, which is 4096 tokens in many versions.
That can be shorter than the assistant's prompt and tools, and Ollama cuts the start of a longer prompt
without an error. An Ollama the script starts gets a longer context; for one
that is already running, set `OLLAMA_CONTEXT_LENGTH` where it is started.

## Running it

```sh
# The local fallback:
./scripts/live-check.sh

# A model on BG10:
SYBIL_LIVE_PROVIDER=openai \
SYBIL_LIVE_BASE_URL=http://bg10.lan:8000/v1 \
SYBIL_LIVE_MODEL=qwen3-32b \
  ./scripts/live-check.sh

# Against xshell's current main instead of the pinned commit:
./scripts/live-check.sh --xshell-main
```

`--xshell-main` runs `cargo update` on the xshell crates and puts `Cargo.lock`
back afterwards. A failure there that does not happen with the pinned commit
means a change in xshell will break the gateway at the next upgrade.

## The workflow

`.github/workflows/live.yml` runs on Mondays at 09:00 UTC, against the pinned
xshell and xshell's main, one after the other. It can also be started from the
Actions tab or with:

```sh
gh workflow run live.yml                         # preferred endpoint, pinned xshell
gh workflow run live.yml -f endpoint=fallback    # local qwen3:8b only
gh workflow run live.yml -f model=other-model -f xshell=main
```

It reads these repository settings (Settings → Secrets and variables →
Actions):

| Name | Kind | Example |
|---|---|---|
| `SYBIL_LIVE_PROVIDER` | variable | `openai` |
| `SYBIL_LIVE_BASE_URL` | variable | `http://bg10.lan:8000/v1` |
| `SYBIL_LIVE_MODEL` | variable | the BG10 model's name |
| `SYBIL_LIVE_FALLBACK_MODEL` | variable | `qwen3:8b` (the default) |
| `SYBIL_LIVE_MIN_SOFT` | variable | `0.6` |
| `SYBIL_LIVE_API_KEY` | secret | the BG10 endpoint's key, if it has one |

Results are kept as a workflow artifact for 30 days. A failed scheduled run
opens an issue, "Live check failing (xshell pinned)" or "(xshell main)", or
comments on the open one.

## The runner

The job runs on a self-hosted runner with the labels `self-hosted` and
`sybil-live`. The runner needs:

- rustup (the toolchain comes from `rust-toolchain.toml`), `curl`, and `gh`;
- Ollama, for the fallback (`brew install ollama` on macOS);
- room for `qwen3:8b` (about 5 GB) and its memory while it runs;
- a network route to the BG10 endpoint.

Register it from Settings → Actions → Runners → New self-hosted runner, add
the `sybil-live` label, and run it as a service (`./svc.sh install`).

**This repository is public, so set up the runner with care:**

- **Require approval for workflows from forks.** Under Settings → Actions →
  General, choose "Require approval for all external contributors". The live
  workflow never runs for pull requests, but a pull request from a fork can
  edit `ci.yml` to ask for the `sybil-live` labels, and without approval it
  would run on this machine.
- **Give the runner its own account.** The check gives a model an
  unrestricted shell that runs without asking, inside a temporary directory
  but with the account's full authority. Run the runner under a macOS or
  Linux account that holds no credentials beyond what it needs: not your own.
- **Keep the BG10 key narrow.** It is a repository secret, readable by any
  workflow that runs on the default branch.

## Upgrades

Not part of the live check, but related: `tests/upgrade.rs` runs in ordinary
`cargo test` and starts this build on a workspace and state directory written
by an older one, in `tests/fixtures/state/`. It checks that both users'
conversations, memory and tasks carry on, and that their sessions are taken
over rather than duplicated.

Before moving the xshell pin, or making any change to what the gateway keeps,
write a fixture from the commit before the change:

```sh
scripts/make-state-fixture.sh 26d9995 v0.1-xshell-e07d8c5
```

The script builds that commit in a temporary worktree, with its own
`tests/write_state_fixture.rs`, or the first version of that file for a
commit older than it. A change to the gateway's interfaces updates the
writer with them, so each version builds against its own commit. Absolute paths in the output become
`@ROOT@`, and the machine's user and host names are replaced. The daemon
takes over the process's signal handling, so each fixture needs its own test
file: copy `tests/upgrade.rs` and change `FIXTURE`.
