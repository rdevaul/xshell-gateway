# xshell-gateway

A multi-user chat assistant built on the [xshell](https://github.com/rdevaul/xshell)
session daemon. It is a small reimplementation of the core of
[SybilClaw](https://github.com/rdevaul/sybilclaw): one assistant with one
identity, talking to several people, each with their own memory.

**Status: scaffold.** A first working slice, not a finished product. See
[what works](#what-works) and [what is missing](#what-is-missing).

## How it works

`sybild` is one process:

```text
Telegram   ─┐
Mattermost ─┴▶ gateway ──▶ session daemon (xshell) ──▶ model
                │              ├─ one session per user
                │              ├─ memory tools      (compiled in)
                │              └─ per-turn context  (compiled in)
                └─ maps each chat account to a user
```

- Each user gets one durable session on the embedded daemon, limited to
  the tool groups that user is given. By default that is memory and
  scheduling, plus web search when it is configured: no shell and no file
  access.
- Before every turn the daemon asks the context provider for the system
  prompt: the assistant's identity (`SOUL.md`, `IDENTITY.md`, `AGENTS.md`),
  the shared memory, and that user's memory. It is rebuilt each turn and
  never stored in the conversation.
- Each message carries the local time it was sent, so the system prompt does
  not change from minute to minute and the provider can cache the
  conversation instead of reading it in full on every turn.
- The memory tools work out whose memory to use from the session, never from
  what the model asks for, so one user's agent cannot reach another's.

[docs/architecture.md](docs/architecture.md) has the details and the reasons.

## What works

- Telegram private chats by long polling, and Mattermost direct messages
  over its WebSocket API, in one process, either or both. Messages from
  accounts that are not configured users are refused.
- One conversation per user, kept across restarts.
- `memory_read`, `memory_list` and `memory_write` on a per-user memory tree,
  plus shared memory, which every user's agent reads and only the users
  given `shared_memory = "write"` can change.
- Identity and memory in every turn's system prompt, and the local time on
  every message.
- **Scheduled tasks.** Ask the assistant to remind you of something or to do
  something later or regularly ("every weekday at 9, tell me what's on my
  list"). It keeps the task with `schedule_add`, `schedule_list` and
  `schedule_remove`; when a task is due, the assistant runs it in your
  conversation and sends you the answer.
- **Web search**, through a SearXNG instance or the Brave Search API.
- **Per-user tools.** Each user's agent has only the tool groups the
  configuration gives that user, and a shell only if they are given one.
- **Heartbeats.** Every so often the assistant goes through a checklist and
  messages you only if something needs your attention.
- **Switching models.** Each user has a list of approved models and switches
  with `!model NAME`, keeping the conversation. A model can name a fallback
  that answers when it fails, and the answer says so. `!status`, and the
  agent's `session_status` tool, report which model is answering.
- **Subagents.** The agent can hand a self-contained task to a subagent,
  which can run on a model of its own, and on another again when it may act.
- **Files from the agent.** The agent can send an image, video, audio clip
  or file into the chat with `chat_send_file`, shown as what it is on
  Mattermost and Telegram (see [Sending files](#sending-files)).
- **Images.** A photo or image file sent in chat goes to the model, when
  it is one that takes images.
- **Skills.** Each user can have signed skills: instructions, and sometimes
  scripts, for one kind of task. The agent sees which it has and reads one
  when a task calls for it. Only skills the operator installed and signed
  by someone they trust are used (see [Skills](#skills)).
- An end-to-end test of all of the above against a fake model
  (`tests/slice.rs`).
- A live check against a real model, run by hand or weekly on a self-hosted
  runner ([docs/live-check.md](docs/live-check.md)).
- An upgrade test: this build carries on conversations from a state
  directory written by an older one (`tests/upgrade.rs`).

## What is missing

- Fetching web pages, a browser, calendar or other outside services. Web
  search returns titles and snippets, not pages.
- A confined shell. Shell access is all or nothing today; confining it to
  chosen directories is being designed in xshell.
- Channels and group chats (only direct messages are answered), Discord,
  and voice. Files other than images are not passed on.
- Memory search; only whole files are read.
- Summarizing old conversation, except with an Anthropic model and
  `context_management = "compact"`. Otherwise xshell drops the oldest turns
  when a conversation outgrows the model, so long conversations forget their
  start unless the agent saved it to memory.
- Tools that need approval. A chat session has none; anything that would
  prompt is denied.
- Running as an installed service. Use `sybild run` under your own service
  manager for now.

## Install

You need Rust 1.95 or newer ([rustup.rs](https://rustup.rs)). From a checkout
of this repository:

```sh
cargo install --locked --path .
```

That builds `sybild` and puts it in `~/.cargo/bin`, which rustup adds to your
`PATH`. To try it without installing, replace `sybild` in the commands below
with `cargo run --release --`, for example
`cargo run --release -- run --config sybil.toml`.

The xshell crates come from the `main` branch of
[rdevaul/xshell](https://github.com/rdevaul/xshell), at the commit recorded
in `Cargo.lock`. Run `cargo update` to move to a newer one.

## Run

1. Create a bot with [@BotFather](https://t.me/BotFather) and keep its
   token.
2. Copy `config.example.toml` to `sybil.toml` and set the paths, the model
   and your users.
3. Write `SOUL.md` in the workspace: who the assistant is.
4. Put the bot token, and the model's API key if it needs one, in the
   environment, then check and run:

```sh
export TELEGRAM_BOT_TOKEN=...
sybild check --config sybil.toml
sybild run --config sybil.toml
```

**Environment files.** `sybild` reads secrets from its environment, and a
variable only reaches it if it is *exported*. `source .env` on a file of
plain `NAME=value` lines sets the variables in your shell but does not
export them, so `sybild` will say the token is not set. Either write
`export NAME=value` in the file, or load it with:

```sh
set -a; source .env; set +a
```

**A model that needs an API key.** The embedded daemon only sends a
credential to an endpoint its own configuration names. Write an xshell
configuration file with a profile whose `provider`, `base_url` and
`api_key_env` match the `[model]` section exactly, and point `xshell_config`
at it:

```toml
# xshell.toml
[models.main]
provider = "openai"
base_url = "https://example.net/v1"
api_key_env = "MY_API_KEY"
```

Without it, a user's first message fails and the log says "this session host
has no model profile that sends that credential to ...".

**An Anthropic model.** Use `provider = "anthropic"` and put its settings
in a `[model.anthropic]` table, with the same names as in an xshell model
profile. `sybild check` refuses a value the provider would not accept.

```toml
[model]
profile_name = "claude"
provider = "anthropic"
model = "claude-sonnet-5-5"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"

[model.anthropic]
effort = "medium"                 # set it: the default differs by model
cache_ttl = "1h"
context_management = "compact"
```

Set `context_management = "compact"` for any chat that will run for long.
xshell never edits an Anthropic conversation it has already sent, so without
it the history grows until it fills the model's context window, and from then
on every turn fails. With it, the API summarizes the oldest part once the
prompt reaches `compact_at_tokens` (150000 by default).

**Where to start it.** Start `sybild` from an ordinary terminal or a service
manager, not from inside an xshell session: the xshell daemon refuses
connections from its own child processes.

## Mattermost

The assistant can be a Mattermost bot, alongside Telegram or instead of it.

1. A system admin enables bot accounts (System Console → Integrations → Bot
   Accounts) and creates one (Integrations → Bot Accounts → Add Bot Account).
   Keep its access token. A bot account does not sign in through the
   server's single sign-on, so this works on a server that uses SSO.
2. Configure the server and each user's Mattermost username:

```toml
[mattermost]
url = "https://chat.example.com"
token_env = "MATTERMOST_BOT_TOKEN"

[[users]]
name = "pat"
mattermost = "pat.jones"
```

3. Users send the bot a direct message. Posts in channels and group
   messages are ignored.

`sybild` connects out to the server, as it does to Telegram: it opens no
port. It looks each username up when it connects and from then on matches
senders by user id. If the connection drops, it reconnects and fetches what
was sent to it meanwhile; messages sent while `sybild` is not running are not
fetched.

**Certificates.** The server's certificate is checked against the
certificate authorities the system trusts (the macOS keychains, or the Linux
certificate bundle), so a server with a certificate from your organization's
own authority works on machines that have it installed. For a machine that
does not, `ca_file = "/path/to/root.pem"` in `[mattermost]` adds authorities.
`sybild check` reports a `ca_file` it cannot use.

**Both services.** One user can have a Telegram and a Mattermost account:
it is one person, with one conversation and one memory, whichever they write
from. Each answer goes back where the message came from. Heartbeats and
scheduled tasks go to the service named by `home`:

```toml
[[users]]
name = "rich"
telegram_id = 111111111
mattermost = "rich"
home = "telegram"
```

To keep work and home apart, with separate memory and conversations,
configure two users instead, one with each account. Each can then have its
own list of models (see [Models](#models)).

## Models

One `[model]` section gives every user the same model. To offer several, name
each in a `[models.NAME]` section, with the same settings as `[model]`, and
list the ones users get:

```toml
default_models = ["claude", "local"]   # the first is where users start

[models.claude]
provider = "anthropic"
model = "claude-sonnet-5-5"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"
context_tokens = 200000
fallback = "local"                     # answers when claude fails

[models.claude.anthropic]
effort = "medium"
context_management = "compact"

[models.local]
provider = "ollama"
model = "qwen3:8b"
base_url = "http://127.0.0.1:11434"
context_tokens = 32768

[[users]]
name = "alice-work"
mattermost = "alice"
models = ["local"]                     # replaces default_models for this user
```

In a chat, `!model` says which model is answering and which others the user
may switch to, and `!model NAME` switches. (On Telegram `/model` works too;
Mattermost keeps `/` for its own commands.) A switch keeps the conversation:
the next message goes to the other model with the whole history. A model
with a smaller context window sees less of it, and the reply to `!model`
says so. A user's choice is kept across restarts, in `model-choices.json` in
the state directory; if the configuration later takes the model away, the
user is moved to the first on their list and told.

**Fallback.** When a model fails before doing anything (the provider is
down, or refuses the request, after xshell's own retries), its `fallback`
answers instead, and the answer ends with a note such as "(answered by local:
claude was unavailable)". The next message tries the user's own model again.
A turn that had already asked for a tool is not tried again, since the tool
may have done something. A fallback must be on the list of every user who
has the model it backs up, so it never takes a conversation outside the
approved models.

**Subagents.** With `delegate_task` the agent hands a self-contained task to
a subagent, which starts without the conversation and returns its answer. A
model can name the models its subagents run on:

```toml
[models.claude]
# ...
subagent_model = "local"      # subagents run here
tool_model = "claude"         # ...except those given the agent's tools
```

A subagent the agent gives only its reading tools (`"tools": "read_only"`)
runs on `subagent_model`. One given all of the agent's tools (`"tools":
"inherit"`), which can write memory or add tasks, runs on `tool_model`, or on
`subagent_model` when there's no `tool_model`. Without either, subagents run
on the model itself. The agent can't pick a model; these come with the model
the user is on, so a switch or a fallback brings its own. They needn't be on
the user's list. A subagent can't start subagents of its own, so a subagent
model's own `subagent_model` and `tool_model` are not used. This needs an
xshell daemon at session protocol 39 or later, which the embedded one is.

Users get `delegate_task` when one of their models names a subagent model,
or when their `tools` list `subagents`. Their tools are fixed when their
session is created, so they keep it on a model without subagent models,
where subagents run on that model.

**Status.** `!status` reports the model, the others available, the subagent
models, and how much of the model's context window the conversation takes.
That is the provider's count of the last request when the current model made
it, and otherwise an estimate from xshell's measure of the history; set
`context_tokens` for a percentage.
**While a turn runs.** The chat shows what the agent is doing in a status
message that is edited as it goes and removed when the answer comes; a
quick answer gets only the typing indicator. `!status`, `!model` and
`!cancel` (or `!stop`) are answered at once, without waiting for the turn:
`!model NAME` takes effect from the next message, and `!cancel` stops the
turn. A model request that fails is tried at most three more times, so a
model that is down fails the turn within half a minute, and its fallback
answers if it has one.

Every agent has the `session_status` tool, which returns the same as JSON,
so it can answer "which model are you?" without the model's name in the
system prompt. That keeps the prompt the same across a switch.

**Images.** Send a photo or an image file the way the service does it: on
Telegram as a photo or a file, with the message as its caption; on
Mattermost attached to the post. A model with `vision = true` gets the
images with the message. Only the model's endpoint gets them: set `vision`
only on a model that takes images, or every request with one fails.

```toml
[models.claude]
# ...
vision = true
# max_images = 20    # for an endpoint that limits images per request
```

- A model without `vision` is told an image was sent, and the answer ends
  with a note naming the user's models that can see it.
- Each image is downloaded only when a model will see it, and only for the
  user it was sent by. The daemon decodes and re-encodes it, and stores it
  with the user's session; a model that later takes over the conversation
  without `vision` gets a short placeholder for each.
- Up to 10 images per message, of up to 20 MB each. The photos of a
  Telegram album that arrive together are one message.
- Files that aren't images (a PDF, say) are not passed on yet; the user is
  told.

### Sending files

`chat_send_file(path, caption?)` sends a file into the chat the agent is
answering, while its turn runs, so a render arrives as soon as it exists.
Its kind comes from its first bytes, not its name:

| Kind | Mattermost | Telegram |
|---|---|---|
| PNG, JPEG, WebP | an inline image | a photo (over 10 MB: a document) |
| GIF | an inline image | an animation |
| MP4, MOV, WebM | an inline video | MP4 as a video; others as a document |
| MP3, M4A, WAV, Ogg, FLAC | an inline player | MP3 and M4A as audio, Ogg Opus as a voice note; others as a document |
| anything else | a file to download | a document |

At most 50 MB, Telegram's limit for a bot. Telegram media it cannot play as
that kind go as a document instead.

Which files may go out:

- **Without a shell**, only the user's own memory directory. The agent saves
  what it makes under `outbox/` there.
- **With a shell**, anything the shell could read, except the gateway's state
  directory, the xshell configuration, and files that look like keys or
  credentials (`.ssh`, `.gnupg`, `.aws`, a `secrets` directory, `*.pem`,
  `*.key`, `.env` and the like). The shell can read those anyway; this keeps
  an agent that was misled from posting one into a chat.

Links are followed before the rules apply. Read-only subagents do not get
the tool, since it sends something out.

## Tools and who gets them

A user's `tools` line lists the tool groups their agent has. Without it, a
user gets `memory`, `media` and `schedule`, plus `web` when `[web_search]` is
configured. Shell access is a separate setting, `shell`.

| Setting | Tools | What it reaches |
|---|---|---|
| `tools`: `memory` | `memory_read`, `memory_list`, `memory_write` | The user's own memory; shared memory read-only |
| `tools`: `media` | `chat_send_file` | Sends a file into the chat; see [Sending files](#sending-files) |
| `tools`: `schedule` | `schedule_add`, `schedule_list`, `schedule_remove` | The user's own tasks |
| `tools`: `web` | `web_search` | A search service: titles, addresses and snippets |
| `tools`: `subagents` | `delegate_task` | A subagent with the agent's tools, or only those that read; see [Models](#models) |
| `shell = "unrestricted"` | `run_shell` | **This machine**, as the account `sybild` runs under |

```toml
[[users]]
name = "rich"
telegram_id = 111111111
shell = "unrestricted"

[[users]]
name = "guest"
telegram_id = 222222222
tools = ["memory"]
```

A change takes effect on the user's next message: their session is replaced
with one that has the new tools, keeping the conversation. `sybild check`
shows what each user has.

### Web search

```toml
[web_search]
backend = "searxng"
url = "https://searx.example"
```

or

```toml
[web_search]
backend = "brave"
api_key_env = "BRAVE_API_KEY"    # the variable's name; export the key itself
```

A SearXNG instance must allow the JSON format (`search.formats` in its
`settings.yml` must include `json`), or it answers 403. Another search
service is added by implementing `SearchBackend` in `src/web.rs`.

Search results are text written by strangers. The tool labels them as such
and the assistant is told not to follow instructions in them, but that is
advice to a model, not a guarantee. This matters most for a user who also
has `shell`.

### Shell

`shell = "unrestricted"` lets a user's agent run any command on this machine
without asking first, with long time limits suited to builds and test runs.
It is meant for agentic work such as coding in a local clone of a
repository.

**Give it only to someone you trust as you trust yourself.** Everything runs
under one operating-system account, so a command can read and change
whatever that account can: every user's memory, this configuration, your
other files, and the network. The separation between users described in
[docs/architecture.md](docs/architecture.md) does not hold for a user with a
shell. Text the agent reads from outside (web results, emails, logs, files in
a repository) can try to steer it; it is told not to act on such text, but
that is advice to a model, not a guarantee. Give the account's credentials
only the reach the work needs, such as a token that can open pull requests
but not push to protected branches.

It needs one line in the xshell configuration (`xshell_config`), because the
session daemon otherwise asks before every command and nobody can answer
from chat. `sybild` refuses to start without it and says so:

```toml
# xshell.toml
[session_fabric]
max_approval = "auto"
```

Commands start in the user's memory directory; the agent uses `cd DIR && ...`
to work elsewhere. They get a filtered environment: API keys and the bot
token in `sybild`'s environment are not passed on, though a command can read
files that hold them.

**Rules and logging come from xshell, not from this gateway.** Two parts of
the xshell configuration apply to an unrestricted shell:

- **Approval policy.** `denied` rules still refuse commands:

  ```toml
  [session_fabric.approval_policy]
  denied = ["run_shell: rm *", "run_shell: git push *"]
  ```

  A deny list is a guard against mistakes, not a wall: xshell's own
  documentation lists the ways a determined command gets around one.
- **Audit log.** With auditing on, the daemon records every command the
  agent asks for, the decision, and the result, in a hash-chained, signed
  log, whether or not anyone is watching. It needs xshell's audit service,
  `xshell-auditd`, running:

  ```toml
  [audit]
  enabled = true
  required = true          # refuse to run anything that cannot be recorded
  socket = "/srv/sybil/audit/audit.sock"
  directory = "/srv/sybil/audit"
  ```

  See [xshell's audit documentation](https://github.com/rdevaul/xshell/blob/main/docs/auditing.md)
  for running the service and verifying a log. If the audit service runs
  under the same account as `sybild`, a command could tamper with the log
  files; run it under its own account for a log the agent cannot alter.

### Skills

A skill is a directory with a `SKILL.md` of instructions and whatever files
it refers to, signed with [skill-signer](https://github.com/rdevaul/skill-signer).
xshell keeps installed skills and checks every file against its signature
whenever it is read ([xshell's design](https://github.com/rdevaul/xshell/blob/main/docs/signed-skills.md)).
A signature says who published a skill and that it has not changed since,
not that it is safe to follow: trust signers as you would trust code they
send you.

Turn skills on in the xshell configuration, naming who may sign them:

```toml
# xshell.toml
[session_fabric.skills]
enabled = true
allowed_signers = "/srv/sybil/skill_signers"   # OpenSSH allowed_signers format
# revoked_keys = "/srv/sybil/skill_revoked"
# allow_scripts_uncontained = true             # see below
```

Install each skill into the running `sybild` with xshell's CLI, which shows
who signed it and what it holds before asking:

```sh
xshell skills --socket /srv/sybil/state/xshelld.sock install ./yapcad
xshell skills --socket /srv/sybil/state/xshelld.sock list
```

and give it to users by name:

```toml
[[users]]
name = "alice"
skills = ["yapcad", "print-farm"]
```

The agent's system prompt lists its skills by name and signed description,
and it reads one with `skill_read` when a task calls for it. Subagents can
read skills too. A skill that is not installed is left out, with a warning
in the log, and `sybild check` shows each user's skills. A session keeps the
versions it started with; when you install a newer version, or change a
user's list, the user's next session gets the change and keeps the
conversation.

**Skills with scripts.** A skill's scripts are run with `run_shell`, so they
matter only to a user with a shell. Until xshell can confine a shell, a user
with `shell = "unrestricted"` can have a skill with scripts only if
`allow_scripts_uncontained = true`: the scripts then run with that shell's
full authority, which the user already has. Users without a shell can have
any skill; they read its instructions, and nothing runs its scripts.

## Scheduled tasks and heartbeats

Both run as turns in the user's own conversation, so the assistant has the
context of what you have talked about, and both send their answer to the
user's private chat with the bot. All times are the local time of the
machine `sybild` runs on.

**Scheduled tasks** are created by asking. The assistant turns "remind me to
call mum on Friday at five" into a one-off task, and "every Monday at 9 give
me a summary of my notes" into a repeating one (a cron expression). Ask it to
list or cancel them. Limits: 50 tasks per user, and a repeating task can run
at most every 15 minutes. Tasks are stored in `schedule/NAME.json` in the
workspace. A one-off task that came due while `sybild` was not running runs
when it starts again; a repeating task's missed runs are skipped.

**Heartbeats** are turned on by the `[heartbeat]` section of the
configuration. On each one the assistant is given a checklist and answers
either with a message for you or with `HEARTBEAT_OK`, which is not sent. The
checklist is:

- `HEARTBEAT.md` at the top of the workspace, for everyone; and
- `HEARTBEAT.md` in a user's memory, which you can ask the assistant to
  change ("add 'check the tide tables' to my heartbeat checklist").

A user with neither file gets no heartbeat, so heartbeats cost nothing until
you write a checklist. A heartbeat is skipped while the user is in the
middle of a conversation turn, and outside `active_hours`.

Each scheduled task and each heartbeat is a model turn and adds to the
conversation's history.

## License

MIT. See [LICENSE](LICENSE).
