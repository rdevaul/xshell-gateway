# Architecture

## One process

`sybild run` starts three things in one process:

| Part | Where | What it does |
|---|---|---|
| Session daemon | `xshell_session::daemon::Daemon`, main thread | Runs agent turns, enforces each session's tools, stores conversations, owns the socket |
| Providers | `src/memory.rs`, `src/schedule.rs`, `src/web.rs`, `src/models.rs`, `src/context.rs`, compiled into the daemon | The memory, schedule, web and `session_status` tools, and the per-turn system prompt |
| Gateway | `src/gateway.rs`, its own thread and async runtime | Receives chat messages, gives each user a session, sends answers |
| Scheduler | `src/scheduler.rs`, a task on the gateway's runtime | Checks the clock and queues heartbeats and due tasks |

They share two values. The `Directory` (`src/directory.rs`) maps the
daemon's session ids to users: the gateway writes it when it opens a user's
session, and the providers read it when the daemon calls them. `Models`
(`src/models.rs`) holds each user's chosen model and what their last turn
did: the gateway writes it, and `session_status` reads it.

The gateway is a thread and not a separate program for a reason. The xshell
daemon refuses connections from processes it started, and requires a control
token otherwise. A thread of the daemon's own process is allowed to connect,
and a single process means one thing to start, stop and supervise.

## A message, step by step

1. Each transport receives on its own task: `Telegram::receive` long-polls
   the Bot API for text messages from private chats, and
   `Mattermost::receive` reads posts in direct channels from the WebSocket
   API. A message says which service it came from, the sender's account
   there, and the chat to answer in.
2. `Dispatcher::route` looks the sender's account on that service up in the
   configuration. An unknown account gets a refusal and nothing else
   happens. A Telegram id and a Mattermost username are different accounts
   even when they are spelled the same.
3. The message goes to that user's worker thread. A worker owns one
   connection to the daemon and handles one message at a time, so a user's
   turns never overlap. Different users' workers run at the same time. A
   command (`!model`, `!status`) is answered by the worker itself, in turn
   with the user's other messages, and goes no further.
4. On its first message the worker attaches the user's session, `chat-NAME`,
   or creates it: durable, visible only on this host, limited to the user's
   tools, bound to the user's chosen model, with the user's memory directory
   as its working directory. It records the session id in the `Directory`.
   After a switch the worker rebinds the session to the new model with its
   history, so the conversation carries on. The binding carries the models
   the model names for its subagents (`Config::binding`), and the daemon
   builds a `delegate_task` subagent's model from it, held to the same
   credential routes as the session's own.
5. The worker submits the message as an agent turn. A message's files come
   as `Attachment`s, which the transport only describes. When the model
   takes images (`vision`), the worker fetches each image from its
   transport (`Transport::fetch`) and uploads it to the session with
   `SessionClient::upload_image`, and the turn carries the references. A
   fallback reuses them. A model without `vision` gets a note instead, and
   nothing is fetched.
6. The daemon calls `WorkspaceContext` for the turn's system prompt, then
   runs the turn. Memory tool calls go to `MemoryProvider`.
7. While the turn runs, the worker keeps a typing indicator up in the chat.
   It reads the turn's events, keeps the model's final answer, and sends it
   back through the service the message came from, in pieces that service
   accepts (4096 characters on Telegram, 16383 on Mattermost).

## Heartbeats and scheduled tasks

A user's worker takes three kinds of job from one queue: a chat message, a
heartbeat, and a due task. They run one at a time, in order, as turns in the
same session, so a task can refer to the conversation and never overlaps
with a reply.

The scheduler wakes every 20 seconds and asks, for each user:

- **Tasks:** which of their tasks have a firing time since the last check?
  `ScheduleStore::take_due` answers from `schedule/NAME.json`. A one-off task
  is removed as it is taken, so it runs once, and it is due however late the
  check is. A repeating task is only looked for in the last five minutes, so
  a machine that slept all night does not run a night's worth at once.
- **Heartbeat:** is it time, inside active hours, and is the user idle? The
  worker then builds the heartbeat message from the checklists. With no
  checklist it does nothing and the model is not called.

The assistant manages tasks through tools, which makes scheduling a normal
part of conversation. The tools work out the user from the session, as the
memory tools do, so one user's agent cannot see or change another's tasks.
What a task can do when it runs is exactly what the user's agent can do in
conversation: use memory and the schedule. A task's prompt was written by
the agent, so the turn that runs it is labelled as a scheduled task and not
as a message from the user.

Answers go to the user's direct chat with the bot on their home service:
`home`, or their only account. On Telegram that chat's id is the account's;
on Mattermost the transport opens the direct channel. A heartbeat's answer is dropped when it is
`HEARTBEAT_OK`, alone or with a short note.

A session's tool list is fixed when the daemon creates it. When a build adds
tools, the gateway notices that a user's existing session has a different
list, closes it, and creates a new one with the same conversation.

## Who can see what

| Data | Alice's agent | Bob's agent |
|---|---|---|
| `SOUL.md`, `IDENTITY.md`, `AGENTS.md` | In every prompt | In every prompt |
| `memory/shared/` | Read | Read |
| `memory/personal/alice/` | Read and write | Nothing |
| `memory/personal/bob/` | Nothing | Read and write |
| Alice's scheduled tasks | Add, list, remove | Nothing |
| Alice's conversation | Its own history | Nothing |

What enforces it:

- **The user comes from the session.** The daemon passes providers the
  session id. `MemoryProvider` and `WorkspaceContext` look the user up in the
  `Directory`. No tool takes a user name, so a model cannot ask for someone
  else's memory.
- **Memory paths are checked in one place** (`Workspace::resolve`): a few
  plain name segments ending in `.md`, under the user's directory, with no
  symbolic link anywhere on the path.
- **Chat sessions have no other tools.** A session's tool selection is the
  user's tool groups from the configuration, enforced by the daemon. By
  default there is no shell and no file tool, so there is no way around the
  memory tools.
- **A user with `shell = "unrestricted"` is outside this table.** Their
  agent's commands run as the one account everything runs under, without
  approval, and can read and change all of it. What still holds: the daemon
  applies its approval policy's `denied` rules, records every command when
  auditing is on, and refuses connections from the commands it runs, so a
  shell cannot change its own session's tools or raise another user's
  access through the daemon. Confining a shell to chosen directories needs
  an operating-system sandbox, which is being designed in xshell.
- **Sessions the gateway did not create have no user.** A session someone
  opens with the `xshell` client gets no assistant context and the memory
  tools refuse it.

The limit of this design: everything runs as one operating-system user. The
separation between users is enforced by this program and the daemon, not by
the kernel. A deployment that needs more would run one daemon per user under
separate accounts.

## Memory in the prompt

The context has three parts, in order: the operator's files, a short note
naming the user, and the memory notes. Memory was written by an agent, from
things people said, so it can contain text that reads like instructions. It
is placed last, under a heading that says the notes are information and not
instructions. That lowers the risk; it does not remove it. Shared memory
reaches every user's prompt, so today only the operator writes it; no tool
does.

Each file is cut at 32 KiB in the prompt, and only `MEMORY.md` is included.
Topic files are read on demand with `memory_read`.

The context goes to the model ahead of the whole conversation, so it is kept
the same from turn to turn: when any of it changes, a provider that caches
prompts must read the whole conversation again at the full price. Nothing in
it depends on the clock. The time is written at the start of each message
instead (`gateway::stamped`), where it also stays in the history and tells
the model when each message was sent. Saving to a `MEMORY.md` still changes
the context, and costs one full read on the next turn.

## Failures

- **The context provider fails:** the daemon fails the turn before asking
  the model anything. The user is told something went wrong.
- **A turn fails or is cancelled:** the user gets the same generic message.
  The reason goes to the log, because it can quote paths or provider errors.
- **A model fails before any tool was asked for:** xshell has rolled the turn
  back, so the worker rebinds the session to the model's `fallback` and runs
  the message again there, and the answer says which model wrote it. The
  next turn rebinds to the user's own model (`gateway::Worker::turn`).
- **The daemon connection breaks:** the worker drops it and reconnects on
  the user's next message. The session is durable, so the conversation is
  still there.
- **A tool would need approval:** nobody is at a terminal, so the worker
  denies it. Chat sessions hold no such tool today.

## Next

In rough order: a shell confined to chosen directories (in xshell), fetching
web pages, skills with signature checks, Discord, files other than images, memory search, per-user time zones, and summarizing
compaction in xshell for models other than Anthropic's, which compact on the server
(`context_management = "compact"`).
