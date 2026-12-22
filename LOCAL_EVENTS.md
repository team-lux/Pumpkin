# Local event socket

Pumpkin can publish a read-only stream of player and server notifications to
one local client on Linux. This is independent of the WebSocket management
server. No socket is opened by default.

Create a private directory owned by the account running Pumpkin, for example
`mkdir -m 700 "$XDG_RUNTIME_DIR/pumpkin-events"` if that runtime directory is
available to the service. Set the absolute path under `[networking]` in
`pumpkin.toml`:

```toml
[networking]
local_event_directory = "/run/user/1000/pumpkin-events"
```

The directory must already exist on a trusted local filesystem with mode
`0700`. Path components cannot be symlinks or include `..`; ancestors must be
owned by root or Pumpkin's effective UID and must not be group- or
world-writable unless they have the sticky bit. The endpoint uses Linux procfs,
and the full path to `events.sock` must fit in a Unix socket address (107
bytes on Linux). Keep the directory private and do not move or replace it
while the server is starting or running. Use a dedicated service account;
processes with the same effective UID are trusted.
The socket has mode `0600`, and the server checks Linux peer credentials before
subscribing the client. A client should also verify the server's effective UID
with `SO_PEERCRED`.

If setup fails, Pumpkin logs a warning and continues without the bridge.
Pumpkin binds under a temporary name in the private directory, then publishes
the verified socket at `events.sock` using a hard link. The filesystem must
support hard links to sockets. Pumpkin never replaces an existing entry at
`events.sock`. If it cannot verify the new socket's identity, it leaves the
temporary entry untouched and does not publish it. A leftover temporary entry
does not block the next start. A forced exit or failed cleanup after
publication can leave a stale `events.sock`. With the server stopped and no
bridge listening, verify any leftover entries are stale sockets before
removing them. Set the path to `""` to disable the bridge.

## Wire format and delivery

Each frame is a UTF-8 JSON-RPC notification followed by LF, at most 2,048 bytes
including LF. No request, authentication message, or subscription message
should be sent. Sending any bytes or closing the write half disconnects the
client. Additional connections are closed without receiving notifications.

The bridge sends these existing management notifications:

- `minecraft:notification/players/joined` and `minecraft:notification/players/left`
  with `params: [{"id":"<uuid>","name":"<player name>"}]`. The fields are omitted
  if absent. A name over 256 UTF-8 bytes closes the connection rather than
  silently dropping a roster event.
- `minecraft:notification/server/started`, `minecraft:notification/server/stopping`,
  `minecraft:notification/server/saving`, and `minecraft:notification/server/saved`
  with no `params`.

It also sends a local-only `pumpkin:notification/chat/global` notification
with `params: [{"id":"<uuid>","name":"<player name>","message":"<message>"}]`.
All three fields are required. `message` is the plain body from the ordinary
Java public chat path, after plugin edits and seasonal changes, before chat
formatting. This observes a broadcast, not delivery to any particular player
or across worlds. Treat the player name and message as untrusted literal text.
Commands, routed nation chat (even when routing fails), Bedrock chat,
cancelled or rate-limited chat, and events with a plugin-specified audience or
changed sender are not published. The bridge follows the route Pumpkin chose;
wait for the `/nc` toggle confirmation before sending private text. Chat is
not exported when `allow_chat_reports` is enabled: Pumpkin's secure chat
path does not verify individual message signatures. This notification is not
sent over the management WebSocket.

The chat name must be nonempty, at most 256 UTF-8 bytes, and contain no
control characters. The body must pass the Java packet's plain-text checks:
at most 256 UTF-16 code units, with no `§`, ASCII control characters or
DEL. If a public chat event cannot meet these bounds or fit the frame limit,
the bridge closes the connection without truncating it or affecting gameplay.
Clients that do not recognize the chat notification need an update before
connecting to a chat-capable server.

It also sends local-only `pumpkin:notification/players/death` with
`params: [{"id":"<uuid>","name":"<player name>","message":"<death message>"}]`
and `pumpkin:notification/players/advancement` with
`params: [{"id":"<uuid>","name":"<player name>","advancement_id":"<advancement id>","title":"<title>"}]`.
All fields are required. `id` and `name` are the player's game profile UUID and
name, not a display name containing team or plugin formatting. `message` is the
final player death component after plugin edits, rendered as plain Java text
through the existing translation table, defaulting to English (US). A custom
component's own template uses its stored locale, while nested ordinary Java
translations use the requested locale (English US by default) and all nested
translation substitutions are rendered recursively. Bedrock-only translation
keys are ignored, and unknown keys use the existing translation-key fallback.
`title` is the English plain text of the announced advancement's title.
`advancement_id` is the namespaced advancement identifier, for example
`minecraft:story/root`.

A death notification is published once for each player death whose message is
broadcast in public chat. It uses the same `showDeathMessages` game rule as the
public announcement, is skipped when a plugin cancels `PlayerDeathEvent`, and
carries the final message rendered with Java translation keys, English (US) by
default, after plugin edits. An advancement notification is published only when
the advancement is announced in public chat: it needs display data,
`announce_to_chat`, and the `showAdvancementMessages` game rule. Advancement
grants that are not announced, including hidden or recipe advancements, are not
published.

For these two notifications, `name` must be nonempty, at most 256 UTF-8 bytes,
and contain no control characters. `message`, `advancement_id`, and `title`
must be nonempty and contain no control characters or `§`; they are limited to
512, 256, and 128 UTF-8 bytes respectively. Those limits keep the largest
escaping case inside the 2,048-byte frame limit including LF. If a death or
advancement notification cannot meet these bounds, it is dropped without closing
the stream or affecting gameplay. Neither notification is sent over the
management WebSocket. Treat every text field as untrusted literal text.

These two notifications are additions to the stream. A strict client that does
not recognize them stops reading at the first one, so upgrade the consumer
before the host starts publishing them, or deploy both sides together.

It also sends local-only `pumpkin:notification/commands/dispatched` with
`params: [{"source":"player","id":"<uuid>","name":"<player name>","command":"<command>"}]`
for a player command and `params: [{"source":"console","command":"<command>"}]`
for a console command. The console form omits `id` and `name`. A player
notification is published after `PlayerCommandPreprocessEvent` passes without
cancellation and the command dispatcher has been invoked. A console
notification is published after `ServerCommandEvent` passes without
cancellation and the dispatcher has been invoked; this covers commands typed at
stdin, the server terminal, and the local console-command socket. The
notification reports that dispatch was attempted, not that the command
succeeded or matched. Commands from command blocks, signs, datapacks, and
plugins are not published, so this is not a complete command record.

`command` carries only the command root: the first whitespace-separated token
of the text handed to the dispatcher after plugin edits. It keeps any leading
slashes the dispatcher received, so a double-slash command appears as `//set`.
All arguments are discarded before the notification is built. If the dispatched
text had at least one further token, the root is followed by the exact marker
` [arguments omitted]`; a bare command is published as its root with no marker.
For example, `/execute run nc <message>` is published as
`execute [arguments omitted]` and a private nation-chat message never appears.
This rule is independent of command names and aliases, so nested wrappers,
namespaced forms, and plugin rewrites of the command text cannot expose
arguments. `source` is the literal `"player"` or `"console"`. `id` and `name`
are the player's game profile UUID and name.

The published `command` must be nonempty, contain no control characters, and be
at most 512 UTF-8 bytes; `name` must be nonempty, at most 256 UTF-8 bytes, and
contain no control characters. Those limits keep the largest escaping case
inside the 2,048-byte frame limit including LF. If a command notification cannot
meet these bounds or fit the frame limit, it is dropped without closing the
stream or affecting gameplay. It is not sent over the management WebSocket.
Treat every text field as untrusted literal text.

This notification is an addition to the stream. A strict client that does not
recognize it stops reading at the first one, so upgrade the consumer before the
host starts publishing it, or deploy both sides together.

WIT v0.2 plugins with the `management.nation-chat.publish` permission can publish
`pumpkin:notification/chat/nation` with
`params: [{"nation_id":<u64>,"sender":"<sender>","message":"<message>"}]`
through the v0.2 SDK's synchronous `Server` resource method, called as
`server.publish_nation_chat(nation_id, sender, message)`. This notification
is local-only and is not sent over the management WebSocket. The WIT host checks
the permission and rejects an empty sender or message, control characters,
senders over 256 UTF-8 bytes, messages over 2,000 characters, and any serialized
frame that exceeds 2,048 bytes including LF. A successful call means best-effort
acceptance by the bounded event stream, not delivery; missing subscribers, lag,
or a slow reader can lose the event.

The same permission and SDK resource can publish
`pumpkin:notification/nations/action` with
`params: [{"nation":"<nation>","actor":"<actor>","action":"<action>"}]`, adding
`"target":"<target>"` only when a target is supplied, through
`server.publish_nation_action(nation, actor, action, target)`. This notification
is local-only and is not sent over the management WebSocket. `action` is an open,
bounded identifier chosen by the plugin, for example `invite`, not a closed enum.
The WIT host rejects an empty or control-bearing field, `§` in any field, `nation`,
`actor`, or `target` over 256 UTF-8 bytes, and `action` over 64 UTF-8 bytes. Those
bounds keep the largest escaped frame inside the 2,048-byte limit including LF.
Success has the same best-effort meaning as nation chat.

The permission check applies only to this WIT v0.2 host call. Legacy native Rust
ABI plugins are fully trusted and have full server access; they are outside this
WIT permission boundary and are not restricted by this permission.

The nation-action notification is an addition to the stream. A strict client that
does not recognize it stops reading at the first one, so upgrade the consumer
before the host starts publishing it, or deploy both sides together.

This is a live, best-effort stream. The client sees only events published after
it has been accepted and authenticated; in particular, a client can miss
`server/started`. There is no player snapshot, replay, or guarantee that
`server/stopping` arrives. The queue holds 64 events. A lagging client or a
write that takes more than one second closes the connection rather than
continuing an incomplete stream. On graceful shutdown, Pumpkin makes a bounded
attempt to send queued frames before closing the socket. After an EOF, error,
or partial frame, reconnect with backoff and treat the missing interval and
the current player roster as unknown.

## Plugin mailbox notifications

Independently of this local event socket, the cross-platform host can enqueue
public-chat, dispatched-command, player event, and console output notifications
into an opted-in plugin's existing mailbox without invoking the plugin. Five
optional permissions gate receipt and never prompt for confirmation:

- `management.global-chat.receive` gates `global_chat` notifications.
- `management.global-chat.receive.v2` additionally selects the version 2
  `global_chat` envelope for recipients that also hold the base permission.
- `management.commands.receive` gates `command_dispatched` notifications.
- `management.player-notices.receive` gates `player_join`, `player_leave`,
  `player_death`, and `player_advancement` notifications.
- `management.console-output.receive` gates `console_output` notifications.

A sixth optional permission, `management.global-chat.decorate`, gates the
separate opt-in Wasm `chat-decoration` interface. A guest using an opt-in world
that imports it can attach optional plain prefix and suffix text to the live
`AsyncPlayerChatEvent` resource it is currently handling. The decoration is
stored on exactly that event, is never cached by player or matched against the
message, and is invalidated when a later handler changes the event format. The
host adds no plugin callback or extra await. Supplying neither side clears the
decoration; a supplied side is UTF-8 bytes, nonempty, at most 128 UTF-8 bytes,
and contains no control characters or `§`. The canonical `plugin` world, its
published interfaces, and the native WIT ABI are unchanged; native WIT guests
stay on the canonical world.

A permission is granted only when the plugin requests it in its metadata and
the server configuration explicitly allowlists it for that plugin or globally.
`blocked_permissions`, at either level, always wins over an allowlist entry.
The plugin must also call `register-mailbox`; only active, non-unloading
plugins receive posts. The reserved sender identity is `"pumpkin"`, which
cannot be registered or posted by a plugin. These notifications are local and
are not sent over the management WebSocket.

Each mailbox payload is UTF-8 JSON with no trailing newline, at most 2,047
bytes, and the exact version 1 contract below. Unknown keys or another version
are not part of this contract. Every text field is untrusted literal text.

- Global chat:
  `{"v":1,"op":"global_chat","id":"<uuid>","name":"<player name>","message":"<message>"}`
  Published only for an ordinary Java public chat line that was not cancelled
  or rate-limited, after plugin and seasonal edits, before chat formatting, in
  the non-secure `allow_chat_reports = false` path, after the broadcast call,
  with no plugin-specified audience and an unchanged sender. `message` is the
  plain chat body and satisfies the Java plain-text checks (at most 256 UTF-16
  code units, no `§`, ASCII control characters, or DEL). Bedrock chat, nation
  chat, and `/nc` lines are excluded. Recipients with both
  `management.global-chat.receive` and `management.global-chat.receive.v2`
  receive instead the version 2 envelope below when a provider attached at
  least one valid prefix or suffix to the event; every other eligible recipient
  receives the exact version 1 envelope above. Each recipient receives one
  notification, never both. If the version 2 envelope cannot be encoded within
  the payload bound, eligible recipients fall back to the version 1 envelope.
- Global chat version 2:
  `{"v":2,"op":"global_chat","id":"<uuid>","name":"<player name>","message":"<message>","prefix":"<prefix>","suffix":"<suffix>"}`
  `prefix` and `suffix` are optional fields omitted when absent, and at least
  one is present. They are the plain text attached to that event by a provider
  holding `management.global-chat.decorate`; they are untrusted literal text,
  never parsed as MiniMessage, never derived from the formatted component, and
  never matched against the message body. Each is nonempty, at most 128 UTF-8
  bytes, and contains no control characters or `§`. The fields keep the same
  `id`, `name`, and `message` values and publication conditions as version 1.
- Player command:
  `{"v":1,"op":"command_dispatched","source":"player","id":"<uuid>","name":"<player name>","command":"<command>"}`
  Published after `PlayerCommandPreprocessEvent` passes without cancellation
  and the dispatcher has been invoked for a Java or Bedrock player command.
- Console command:
  `{"v":1,"op":"command_dispatched","source":"console","command":"<command>"}`
  Published after `ServerCommandEvent` passes without cancellation and the
  dispatcher has been invoked. This covers stdin, the server terminal, and the
  local console-command socket.
- Player join:
  `{"v":1,"op":"player_join","id":"<uuid canonical>","name":"<player name>","timestamp_ms":<u64>}`
  Published after the awaited `PlayerJoinEvent` handlers finish and the event
  was not cancelled, after the join broadcast and log line, for Java, Bedrock,
  and simulated player joins through `World::announce_player_join`. A cancelled
  `PlayerJoinEvent` suppresses this notice. `id` and `name` are the joining
  player's game profile UUID and name. `timestamp_ms` is the checked UTC
  Unix-epoch millisecond time when this notice is published. It is wall-clock
  time rather than a shared monotonic clock, so consumers coalescing a window
  must tolerate clock steps; a clock before the epoch or an out-of-range value
  drops the notice. The existing local management
  `minecraft:notification/players/joined` event and its earlier timing are
  unchanged. No plugin event handler is added or called by this notice.
- Player leave:
  `{"v":1,"op":"player_leave","id":"<uuid canonical>","name":"<player name>","timestamp_ms":<u64>}`
  Published after the awaited `PlayerLeaveEvent` handlers finish and the event
  was not cancelled, after the leave broadcast and log line, only on the
  actual-leave path through `World::remove_player` with event firing. A
  cancelled `PlayerLeaveEvent` suppresses it. Dimension changes,
  cross-dimension respawns, and credits-entry transfers do not publish this
  notice. A rare concurrent disconnect that finds the player detached between
  worlds during a transfer can miss this notice because no leave event runs for
  that detached path. The notice is published at most once per leave; later
  removal calls after the player has been detached do not publish again. `id`
  and `name` are the leaving player's game profile UUID and name, matching
  `player_join`. `timestamp_ms` uses the same checked UTC Unix-epoch millisecond
  meaning as `player_join`: it is wall-clock time rather than a shared monotonic
  clock, so consumers coalescing a window must tolerate clock steps, and a clock
  before the epoch or an out-of-range value drops the notice. Only these
  identity and time fields are published; the leave message, kick or disconnect
  reason, address, and player data are not included. The existing shutdown kick
  and leave handling and the local management
  `minecraft:notification/players/left` event and its earlier timing are
  unchanged. No plugin event handler is added or called by this notice.
- Player death:
  `{"v":1,"op":"player_death","id":"<uuid>","name":"<player name>","message":"<death message>","timestamp_ms":<u64>}`
  Published after the public death-message broadcast, only when
  `showDeathMessages` is enabled and `PlayerDeathEvent` was not cancelled.
  `id` and `name` are the dead player's game profile UUID and name; `message`
  is the final death component after plugin edits, rendered as plain Java text
  through the existing translation table, defaulting to English (US). A custom
  component's own template uses its stored locale, while nested ordinary Java
  translations use the requested locale (English US by default) and all nested
  translation substitutions are rendered recursively. Bedrock-only translation
  keys are ignored, and unknown keys use the existing translation-key fallback.
  No plugin event handler is added or called by this notice.
- Player advancement:
  `{"v":1,"op":"player_advancement","id":"<uuid>","name":"<player name>","advancement_id":"<advancement id>","title":"<title>","icon":"<item id>","timestamp_ms":<u64>}`
  Published after the public advancement broadcast, only when the advancement
  has display data, `announce_to_chat`, and `showAdvancementMessages`. `id` and
  `name` are the player's game profile UUID and name; `advancement_id` is the
  namespaced advancement identifier; `title` is the English plain text of the
  advancement's display title. `icon` is the namespaced item identifier from
  the advancement display's item icon, and is omitted only when no actual
  display item icon is available. No plugin event handler is added or called
  by this notice.
- Console output:
  `{"v":1,"op":"console_output","seq":<u64>,"stream":"stdout","text":"<text>"}`
  Published by the host console capture path for rendered tracing events written
  to the console writer when console logging is enabled (respecting the
  configured console filter) and for `CommandSender::Console` feedback printed
  by command execution. `seq` is a host-wide capture allocation sequence. Each
  successful capture takes its number under a nonblocking ordering try-lock;
  capture attempts that lose that try-lock add a pending skip that the next
  successful allocation consumes. Delivered values are strictly increasing per
  recipient, but `seq` records capture allocation order, not an exact process
  stdout write order: tracing lines are captured after the console writer writes
  them, `CommandSender` feedback is captured after its `println!`, concurrent
  producers can interleave at stdout, and there is no total order with host
  notifications. Sequence values are allocated only after the nonblocking
  receiver eligibility precheck reports a possible receiver (registry contention
  counts as possible), so a plugin that becomes eligible later can start at any
  value. There is no replay: losses before the first received value, while no
  receiver is eligible, or after the last delivered value produce no observable
  gap. A jump between two consecutive delivered values means at least one
  sequence value was skipped without delivery to that plugin (capture-order
  contention, busy registry or mailbox, full console queue, recipient unload, or
  encoding failure during the interval). `stream` is currently always
  `"stdout"`.

This is not a raw stdout or stderr byte capture. It captures only the two host
paths above. Stderr, direct `println!` or `eprintln!` output outside console
`CommandSender` feedback (such as permission prompts, panic and backtrace text,
and startup argument warnings), Wasm/WASI guest stdout and stderr inherited by
the host, writes from native libraries, output before the server is registered,
and logs emitted by the `lux-discord` plugin (excluded to avoid console-feedback
self-echo) are not captured. At most 4,096 UTF-8 bytes of each capture input are
examined. ANSI and terminal escape sequences and control characters other than
tab and newline are removed, trailing line endings are trimmed, and `text` is
capped at 900 UTF-8 bytes. Input cut off by the examination bound or output cut
off by the text cap is marked with the exact suffix ` [truncated]` (including a
capture whose remaining content was only stripped controls or oversized input,
which can be just that suffix); a non-truncated capture with no remaining text
is omitted. Each envelope fits the 2,047-byte payload limit. Capture never logs
the captured text or its own drop warnings, and no capture is performed for the
permission unless an eligible receiver exists. Like the console output it
captures, `text` can contain secrets; grant the permission accordingly.

For the player notices, `timestamp_ms` has the same checked UTC Unix-epoch
millisecond meaning as `player_join`; a clock before the epoch or an
out-of-range value drops the notice. `name` must be nonempty, at most 256 UTF-8
bytes, and contain no control characters. `message`, `advancement_id`, `title`,
and optional `icon` must be nonempty and contain no control characters or `§`,
limited to 512, 256, 128, and 256 UTF-8 bytes respectively. A notice that cannot
meet these bounds or fit the 2,047-byte payload limit is dropped without
affecting gameplay. The fields are untrusted literal text. For version 2 global
chat, `prefix` and `suffix` are each limited to 128 UTF-8 bytes with no control
characters or `§`; those bounds keep the largest escaping case within the
2,047-byte payload limit.

For command notifications, `command` is the full text handed to the dispatcher
including arguments (for player commands, after `PlayerCommandPreprocessEvent`
plugin edits). It is not trimmed, reduced to the command root, or matched
against command names, so it can contain private
content: direct or nested nation-chat messages such as `/nc <message>` and
`/execute run nc <message>`, other command arguments, and secrets all appear
verbatim in the mailbox notification. Grant `management.commands.receive` only
to trusted staff-log consumers. The separate local event stream's
`pumpkin:notification/commands/dispatched` notification keeps its root-only
` [arguments omitted]` redaction and is unchanged.

The command must be nonempty and contain no control characters. It is included
in full when the serialized envelope fits the 2,047-byte payload limit. If the
full command would not fit, the host keeps the longest UTF-8 character-boundary
prefix for which the envelope still fits with the exact suffix ` [truncated]`
appended, using the actual player identity and JSON escaping to compute the
available budget; it never truncates inside a UTF-8 code point. A command that
contains a control character, is empty, or leaves no room for its prefix and the
suffix is dropped. Commands from command blocks, signs, datapacks, and plugins
are not published; routed nation chat lines and the bare `/nc` toggle return
before dispatch and are not published. Invalid notifications are dropped.

Publication is synchronous and nonblocking. Each registered plugin load keeps
three bounded queues: its existing plugin-to-plugin mailbox of at most 64
messages of up to 16 KiB each, a distinct host-notification queue of at most 64
payloads of at most 2,047 bytes each, and a separate host console subqueue of at
most 64 payloads of at most 2,047 bytes each. None can consume or displace
pending messages in another. The registry is read with a nonblocking try-read
and each recipient queue with a nonblocking try-lock; absence, missing
permission or mailbox registration, a full queue, busy registry or queue
contention, or a recipient unload drops the message without affecting gameplay.
Host-side loss counters cover registry-busy, recipient-busy, and recipient-full
drops for both host queues; notice drops log one warning per category on the
first drop, while console capture drops only advance their counters because
logging from the capture path would recurse through the console writer. These
counters are not visible through the current WIT API. Success means queued, not
delivered. There is no replay, snapshot, persistence, or acknowledgement.
Pending host notifications and captured console output are discarded when the
recipient unloads; unloading another plugin leaves them queued. All three queues
are drained in enqueue order by `poll-message`, so ordering is FIFO per
recipient mailbox only; there is no total order across concurrent players,
chat versus commands, joins, leaves, deaths, advancements, console output, or
this local event stream.

## Plugin configuration folder

Wasm plugins that request and are granted `fs.read.config` also see the server
working directory's `config/<plugin name>` folder preopened read-only at
`config` in their sandbox. The host exposes only that plugin's folder. It does
not create the folder: if `config/<plugin name>` is missing or is not a
directory, or if either `config` or `config/<plugin name>` is a symbolic link,
the guest gets no `config` preopen. Wasmtime opens preopens by host path, so
this check does not cover a concurrent host process replacing a checked
directory before the preopen is opened. Writes through the preopen are denied.
The existing `plugins/data/<plugin name>` preopen and its permission gating and
creation behavior are unchanged. Plugin names that are empty, `.`, `..`, or
contain `/`, `\`, `:`, or NUL are rejected before any data or config folder
path is constructed. Native WIT and legacy native plugins are outside the WASI
sandbox and keep their existing direct host filesystem access.
