# Changelog

## 0.7.16

Close a workspace from your phone.

### Added

- **Rover can close a workspace.** Mars refuses if something in it is still working, or if it is the
  last one in the session.

### Fixed

- **Claude's own summary is no longer shown as your request.** After a long conversation was
  shortened, a row could say you had asked for the summary's opening words.

## 0.7.15

See what an agent made, from your phone.

### Added

- **Rover can show what an agent made.** Past turns now carry the files and Claude pages the agent
  made by running something, as well as the ones it edited.
- **Rover can open pictures.** PNG, JPEG, GIF and WebP files up to 4 MB.

## 0.7.14

Rover's chat can act, but only when you press the button.

### Added

- **Start work from Rover.** Send a task from your phone and Mars opens the project, starts Claude
  and gives it the task, in a separate copy of the project if you ask for one. The tab you have open
  at the desk stays where it is.
- **Rover's chat can offer to act.** Ask it to pass something on, start work or find a document and it
  answers with a card. Nothing goes to an agent until you press Send.

### Fixed

- **Rover's chat can only read.** It was meant to look and suggest, but Claude was still handed every
  tool it has, along with your connectors, and could message another agent without you pressing Send.
  It now gets three: read a file, search, and list files.
- **When Claude cannot answer in the chat, Rover is told why.** The reason, such as not being logged
  in, was dropped.
- **The chat recovers when its conversation is gone.** Every question after that failed; it now starts
  a new one.
- **An agent can be written to right after a restart.** Mars waited for a slow timer before it looked
  at what each terminal was running.

## 0.7.13

Every terminal keeps its own conversation, and its own size.

### Added

- **Pick a terminal's conversation from Rover.** When Mars cannot tell, Rover asks. The likeliest
  come first with the reason for each, and the folders can be walked. Mars holds the pick through a
  restart and drops it when the terminal moves to another conversation. Automated calls and old
  copies are not offered.
- **`mars new` names the session for you.** Without a name it used to stop with a usage error. It now
  picks three words, as a bare `mars` does. Rover offers one too when you start a session there.

### Fixed

- **A terminal keeps its Claude conversation.** Mars lost it when Claude was started in another
  folder or its conversation moved to the background, and could show an old copy instead. The board,
  Rover and restart now share one answer, read from Claude's own live records. When those do not
  say, the row says why.
- **A restart never opens a guess.** An agent comes back in its own conversation, in the folder it
  ran in, or as a plain shell. Mars no longer types `claude --continue`.
- **A terminal gets its size back when the phone leaves.** It stayed phone-sized on the desk, with
  Claude squeezed into a corner, until somebody typed in it.

## 0.7.12

Every row says what its pane is doing, from the record instead of a model's guess.

### Added

- **A ready-made Mars.** `curl -fsSL https://mars-terminal.com/install.sh | sh` downloads the build
  for your Mac or Linux machine in seconds and checks it. Before, everyone compiled Mars first.
  `mars ssh` uses the same installer on a remote machine. It compiles only where there is no build.
- **Alerts with Rover closed.** A phone that turns alerts on hears from this machine when an agent
  needs it. The machine sends them itself, encrypted, through Apple's or Google's push service.

### Changed

- **Rows are read, not guessed.** An agent's row shows its conversation's title, what you last
  asked and the latest thing it did, said or is asking. A shell's row shows the last command, how
  it ended and its last line. The board, tab marks, briefing, watches, alerts, goals and name
  suggestions all read the same facts, so they cannot disagree.
- **No model runs unless you ask.** Automatic summaries, briefings, names and goals no longer call
  one. Questions, shell translation and Explain (`s` in the workspaces panel) still do.
- **zsh and bash report their commands.** Mars loads a small hook after your own startup files. Your
  prompt, history file and settings stay as they are.

### Fixed

- **Keys on the screen stay on the machine.** Key-like strings are now removed from every request,
  not only from searched history.
- A prose question from an agent counts as waiting on you; it used to read as idle.
- A conversation is found when the agent was started in a different folder from its pane.
- A model the provider has retired is asked once, not on every call.
- An upgraded Mars takes over from an older `mars keyd` still running with the old model list.

## 0.7.11

A Rover link reaches the session it was made for, even after that session is renamed.

### Fixed

- **A renamed session keeps its phone.** A Rover link names a session and carries its instance id.
  The bridge looked the name up first, so after `0` was renamed and a new session took the name
  `0`, a phone paired to the old one was shown the newcomer's board and its keys were sent there.
  The bridge now looks for the instance first and tells the phone the session's new name; a link
  whose instance has gone (the session was started again) still reaches the session by name.

## 0.7.10

A new session gets a name you can picture instead of a number.

### Changed

- **Sessions are named in three words.** A bare `mars` used to call its session `0`, then `1`, on
  every machine alike. It now picks an explorer, what it is doing or which way it is going, and a
  place: `probe-finds-ice`, `tug-into-orbit`. No two sessions on a machine share a first word (or,
  while letters last, a first letter), so `mars attach probe` and `mars attach p` both work —
  `attach` now takes any unique prefix. `mars new <name>` and existing numbered sessions are
  unchanged, and a generated name still gets an AI-suggested name offered, as a number did.

## 0.7.9

ngrok's refusals are shown whole, and the one that means "update ngrok" says so.

### Fixed

- **ngrok's message, in full.** ngrok quotes inside its error (`version "3.3.1" is too old`), and
  Mars cut the message at the first quote, so a server showed only "Your ngrok-agent version \".
  The message is now read escape by escape.
- **ERR_NGROK_121.** An ngrok agent older than ngrok accepts for the account is refused on its next
  start. Mars now says so, with the fix: `ngrok update`, then `mars pair` again.
- **"Blocked on this network" only when it is.** When a running bridge's link did not reach it, the
  link was labelled "blocked on this network right now" whatever the cause. The usual cause is now
  another machine answering a shared address, which the warning above names; the label says the
  link does not reach this machine and points there.

## 0.7.8

A conversation's history is read in turns, and each turn is kept once read.

### Changed

- **History in turns, not bytes.** Rover could only ask for the end of a transcript by size, and
  tool output is nearly all of a transcript's bytes: on the largest transcripts, 8 MB held between
  one and ten of the things the person had said. `agent.history` now returns the last N turns, each
  with what was asked, what the agent said back in full, and its tool calls as a count, and says
  where to ask from for the turns above.
- **Kept turns.** A turn that has ended cannot change, so each one read is written to
  `~/.mars/turns/<conversation>.jsonl`, a turn to a line, and served from there afterwards. Only the
  turn still open is read from the transcript. Ten turns take 0.25 to 1 s the first time on
  300 MB to 1 GB transcripts; thirty take about 0.1 s once kept.

## 0.7.7

Up to three machines can share one free ngrok account, and a machine can be reached through
Tailscale instead. Rover's talk can use a speech provider on the machine, Claude Code's menus
reach the phone as choices, and a Claude conversation says who sent each message.

### Added

- **Three machines on one ngrok address.** A free ngrok account has one address, so a second
  machine with the same authtoken printed a link nobody could reach: the first machine answered
  it and refused the token. Each machine now holds one endpoint: the address, or a private one
  named after its machine id. Links carry the machine id in their path (`/m/<id>/ws`), the
  machine holding the address passes the others on, and when it stops another takes the address
  within about 20 seconds. Upgrade the machine that holds the address first. Links printed
  before this still reach that machine.
- **`mars pair --via tailscale`** publishes the bridge with Tailscale Funnel and prints a link to
  the machine's own `ts.net` name. Remembered per machine; chosen by itself when ngrok is absent
  and Tailscale is present. Written against Tailscale's documented commands and not yet run on a
  real tailnet.
- **Rover's talk through a speech provider on the machine.** Connect Groq, Cloudflare Workers AI or
  ElevenLabs; the key stays in `~/.config/mars/speech.json` (0600) and never crosses the bridge.
  With Cloudflare, words stream back while talk is held, with a count of those that are settled.
  `mars speech test` re-checks the linked provider.
- **Claude Code's menus reach the phone.** A numbered permission menu is read off the screen, the
  pane is marked blocked, and each option goes to the phone with the keys that choose it and the
  lines above the question.
- **Decision briefs.** A workspace note can carry the goal, what is done and what the choice turns
  on for a blocked pane, with one action marked as recommended.

### Changed

- **A Claude conversation says who sent each message.** Background task results, other agents'
  reports, compaction summaries and programmatic prompts are no longer shown as the person's own
  words, and Claude Code's request bookkeeping leaves no row.
- **Groq defaults point at models Groq still serves**, and a stored tier file no longer keeps
  retired models in front of the shipped ones.

### Fixed

- **Claude Code running as `claude.exe`** (as its npm package installs it, Linux included) is
  recognised as an agent again, so its conversation is identified and a reboot resumes it.

## 0.7.6

The manager's replies reach Rover again.

### Fixed

- **Rover dropped every manager reply.** Since 0.7.1 the bridge answered `manager.board`,
  `manager.memos` and `manager.health` labelled with the session's directory instead of the type
  that was asked for, because a local variable shadowed it. Rover files replies by type, so it
  never saw the manager's memos, whether the manager was on, or whether Rover's own agent was
  ready. Each reply now carries the type it answers, and the selfcheck asks for all three.

## 0.7.5

A machine that already has a public address can serve Rover with no tunnel, and a session that
is stopped without warning comes back with the workspaces it had.

### Added

- **`MARS_BRIDGE_BASE` serves the Rover bridge with no tunnel.** A hosted machine is given a
  public address by its provider, so starting ngrok there added a second route and an account
  nobody should need. Set it to that address (`https://…`, or `http://127.0.0.1:8787` on the
  machine itself) and `mars pair` binds its port and starts no tunnel. The pairing token is
  unchanged. Pairing links now keep the address's own security: `https` gives `wss`, `http`
  gives `ws`.

### Fixed

- **A workspace opened just before a hard stop did not come back.** The backup of a session's
  workspaces was written once a minute, so a session removed without warning (a hosted machine
  put to sleep, a laptop losing power) lost anything opened since the last write. Opening,
  closing and naming a workspace now write it at once.

## 0.7.4

`mars pair` next to a service that already runs ngrok. 0.7.3 stopped the
bridge adopting that service's tunnel, but the bridge then always started an
agent of its own, which cannot get a hostname when the account's one domain is
taken. The bridge now rides the agent that is already there, and can share a
free plan's single domain by path. Sessions opened by mistake stop piling up,
`mars ls` keeps its order as new ones are made, closing a file or a shell
really closes it, and a workspace has one name. The web terminal stops leaving
old rows on screen and answers keystrokes about 60 ms sooner.

### Fixed

- **Every bridge start was unreachable for about two minutes.** `mars pair` tests its public URL
  by fetching its own `/ws` through the tunnel, and only started accepting connections after that
  test, so nothing could answer it. Every probe ran out its 12 s, phones queued in the backlog, and
  the test then blamed a VPN. Connections are now accepted from the moment the port is bound.
- **The web terminal showed stale rows after a resize, until a reload.** Re-registering a mirror
  dropped the bridge's handle on the old one, but its reader thread held the socket, so the
  daemon kept drawing the old-size target and the bridge kept forwarding it into the same browser
  terminal. Replacing a mirror now ends its stream, a closed tab ends its mirror, and mirror state
  is per connection, so two desk tabs no longer take over each other's keystrokes.
- **Every web-terminal frame could wait up to 50 ms in the bridge.** Queued frames were sent only
  after a 40 ms read timeout and a 10 ms sleep. They now go out within `bridge_poll_ms` (4), with
  Nagle off. A mirror's size and ack notices share one ordered queue with its bytes, so they can
  no longer overtake them, and consecutive frames go out as one message.
- **A mirror redraw arrived in pieces.** ratatui flushes the cursor mid-draw, so one redraw left
  as two or three frames a browser could paint between. Each is now one frame, wrapped in
  synchronized output (DEC 2026).
- **`mars pair` could not get a tunnel next to another ngrok agent.** It now asks the existing
  agent's local API for one endpoint, `mars-<port>`, forwarding to the bridge. Nothing about that
  agent's own endpoints, config or process changes. The endpoint is removed on Ctrl-C, `SIGTERM`
  or `SIGHUP`, only when the one by that name still forwards to the bridge. A pinned domain the
  agent already serves is refused before any request, and an endpoint that lands on such a host
  is removed at once, because pooling would split that host's traffic. If the agent drops the
  endpoint, the bridge adds it back every `rover_tunnel_heal_secs`. `MARS_NGROK_ATTACH=0`
  restores the separate agent.
- **A free plan's one domain can now carry the bridge too.** An `.internal` endpoint to the
  bridge port, on an agent that serves the pinned domain, is adopted at that domain, so a traffic
  policy can forward `/ws` to the bridge and leave the rest of the domain to the other service.
  The reachability probe now asks for `/ws` rather than the root, since that is the path such a
  policy routes. ROVER.md has the config.
- **On a free plan whose one domain is taken, `mars pair` sets Rover up with its own account.**
  It recognises the case from the other agent's domain, without sending that agent anything, and
  in a terminal it asks for a second free account's authtoken once. It writes a config of its own
  on its own API port, starts the agent, pins the domain the account was given and records the
  config for every later start. A token that does not work never replaces one that did, and the
  machine's existing token is refused. `mars pair --own-ngrok` runs it on demand or replaces the
  account, and reads a piped token so it can be scripted. `--check` checks the account the bridge
  will actually use.
- **ngrok's own errors end the wait.** The bridge read only the URL from ngrok's log, so a
  rejected token or a taken domain looked like a 25-second timeout. The first `ERR_NGROK_` line now
  fails the start at once, with that error in words.
- **`mars pair` on a running bridge with no tunnel** now adds the endpoint to a foreign agent and
  prints the QR, instead of failing.
- **Opening `mars` and quitting at once left a session behind.** Quit detaches, so every session
  ever opened stayed in `mars ls` until killed. Quitting a session nothing has happened in (no
  command sent to a shell, no edit, no agent turn, nothing running) now asks first: `y` or Enter
  ends it, `n` keeps it running. A session that has been used is never asked about, even after its
  pane is closed or its file saved.
- **`mars ls` reshuffled as sessions were made.** It sorted by name, so each new auto-numbered
  session landed above the named ones, and `10` above `2`. Sessions are now listed oldest first,
  by a birth record kept beside the socket that moves with a rename and survives a reboot.
- **Closing a file or a shell left a scratch buffer behind.** `C-x k` swapped another buffer
  into the pane, a shell's `exit` turned its pane into an editor, and `C-x 0` did nothing on a
  workspace's last pane, so nothing ever really closed. Each now closes its pane, the workspace
  when that was its last pane, and the session when that was the last workspace (the manager's
  hidden tab does not count). A clean `exit` closes at once; a failed one keeps its notice until
  Enter. `C-x k` on a file with unsaved changes now asks first; it used to drop them.
- **Summaries and briefings ran with no model, and nothing said so.** Keys came only from the
  environment of whatever started the session daemon, so a key set in one shell never reached a
  session started from another. Every summary was then a keyword guess ("failed: failure in
  output" for any Claude Code pane), and every briefing was "nothing needs you".
  - **`mars setup` now chooses a model integration** after install. The installer asks; it tests
    the choice before saving it, and `--check` reports it. **Claude Code** runs every model
    feature through an isolated `claude -p` on your subscription, with no key: no tools, MCP
    servers, settings, CLAUDE.md or saved session. That is about 600 tokens a call instead of
    ~30,000 for a plain `claude -p`, with Haiku for summaries and Sonnet for Ask, an hourly cap
    and a timeout. It can also switch on the manager. **Groq** keeps its key in `config.json`,
    private, rather than in the environment that every pane shell inherits.
  - **The choice is read per call**, so running sessions switch without a restart. A chosen path
    never rotates to some other key.
  - **A key broker that has gone no longer blocks the chosen path.** A session keeps the broker
    route it was attached with, so after the ssh forward it came through closed, every call
    still went to that socket and failed ("Connection reset by peer"). A dead route now gives
    way to the chosen path at once, and so does a forward that accepts and hangs up because
    nothing listens at its far end. A broker that answered and refused (a spent plan) still
    has the last word. `--check` names the broker and the path behind it.
  - **Sessions now say when there is no model**, and point at `mars setup`.
- **One rename for a workspace.** "Rename pane" and "Rename tab" were two names for one place,
  and the board, tab bar and pane border could disagree. They are now **Rename workspace**
  (`r` in `C-t` space warp), the same rename Rover uses.

## 0.7.3

The bridge stops adopting other people's tunnels. On a host that already runs
ngrok for something else, `mars pair` put that service's URL in the QR and
then told you to stop a service it did not own. A tunnel is now Mars's only
if it forwards to the bridge; everything else is named and left alone. And
`pair --help` prints help, not a credential.

### Fixed

- **`mars pair` adopted a foreign ngrok tunnel.** On a host already running ngrok for
  another service, the bridge read the first `public_url` on `:4040` and put that
  service's URL in the QR; the phone reached an unrelated app, `--check` called it a live
  bridge and then a dead one, and the remedy said to stop an agent Mars never started.
  A tunnel is Mars's only if its upstream is the bridge port (and its host matches a pinned
  `--domain`). Anything else is reported as another agent's and left alone. `MARS_NGROK_API`
  names the agent API to read; `MARS_NGROK_CONFIG` gives the agent Mars starts a config of
  its own; `NGROK_AUTHTOKEN` passes through. (#6)
- **`mars pair --help` started the bridge and printed the pairing token.** `pair`, `serve`
  and `qr` now print usage on `--help` and exit 2 on an unknown flag, before anything is
  started or printed. (#6)

## 0.7.2

The desk gets faster, and the parts of Rover that were guessing start
measuring. 0.7.1 put a second shell on a screen; this release is about what
that shell costs — keystroke latency, repaint cost, and the two places the
host was quietly ignoring what it had been told.

Nothing here changes how you connect. The remote route is unchanged.

### Fixed

- **A keystroke echo was waiting a whole poll interval, not half of one.**
  `app.tick()` drains PTY output by polling and nothing wakes the loop when a
  PTY becomes readable. The keystroke IS an event, so it wakes the loop and
  resets the timer — and the shell then echoes about 0.1 ms later, which is
  not an event, so the echo sits until the full interval times out. The naive
  reading of a 16 ms poll is a mean 8 ms wait; the real one was 16 ms every
  time, because typing always restarted the clock immediately before the byte
  it was waiting for arrived. The loop now polls tightly for 50 ms after
  input and idles at its normal cadence otherwise, so idle CPU is untouched.
- **The push gates ignored your configuration.** `push_min_stall_secs`,
  `push_stale_secs` and `push_cooldown_secs` are documented as editable and
  written into `~/.config/mars/tuning.json` on first run — and the one code
  path that reads them passed the compiled defaults instead. Every install
  ran the built-in numbers, and the ten-minute stall floor could not be
  lowered even to test the feature.
- **The notification cooldown re-armed on every reconnect.** It was held per
  connection, on the argument that the phone's own 60-second dedup covered
  the replay. That window is 60 seconds and the cooldown is an hour, so any
  reconnect more than a minute apart re-notified the same stalled pane — and
  reconnects are routine. One interrupt per pane per hour quietly became one
  per minute under a flapping link.
- **Nothing bounded interrupts across the machine.** The per-pane cooldown
  rations one workspace; three stalled workspaces each passed their own gate
  and buzzed seconds apart, because boards arrive about once a second. What a
  reader experiences is the total, so the total is now bounded — and a
  ceiling that drops something says so in `mars manager health` rather than
  suppressing it silently, because reaching it is a claim about the
  classifier rather than about the day.
- **The conversation could only be read from its end.** The pull at the top
  of the timeline grew a row count, which was never what ran out: the host
  reads a byte window, and 512 KB of a long transcript is a handful of rows.
  Measured on a 221 MB session here, that was twelve rows — about 0.1% of the
  conversation, with the 300-row cap unreachable by a factor of twenty-five.

### Added

- **Pull earlier conversation in, a megabyte at a time.** The window grows
  backwards and always ends at the live end, which is what keeps it simple: a
  window that stopped short could hold a tool call whose result lay below it,
  and that row would report "running" for ever. The reply now carries where
  the window began and how long the file is, so "you have reached the
  beginning" is something the host knows rather than something the client
  infers from a row count.
- **Keystroke-to-paint, measured.** A keystroke carries a stamp and the host
  echoes it on the frame that answers it, so the diagnostics overlay shows
  real p50/p99 latency instead of an estimate. Optional on the wire: a client
  that says nothing is answered as before.
- **Mirror frames travel as bytes.** A repaint of a 200×50 grid is ~45 KB of
  ANSI, which base64 inflated by a third and the browser then walked
  character by character to undo — about 250 KB of garbage per frame, and at
  ten frames a second that is the GC pause people read as a terminal being
  unreliable rather than merely slow. Opt-in from the client, with base64
  kept for a release.
- **A mirror can scroll.** The web terminal suppressed the mouse wheel
  outright, and the reason was sound — a browser terminal encodes an
  unhandled wheel as arrow keys, which arrived here as a burst of Up/Down and
  moved the selection. What was missing was never the handling but a channel;
  the wheel now travels as a wheel, carrying the pointer's position so it
  reaches the pane under it.
- **`push_enabled`, `push_max_per_hour` and `push_max_per_day`** — the off
  switch and the two ceilings, in `tuning.json` with the rest.

### On the desk, via the hosted app

The browser client updates independently of this crate: the desk mirror now
renders on the GPU, its resize negotiation waits for the drag to settle
rather than asking the daemon to re-render fifty times, and typing at a
prompt draws ahead of the round trip. Pressing a breadcrumb opens the places
it can take you rather than navigating on the press — a tap reads, a hold
commits, which is the rule every other surface already followed.

### Note

`SESSION_PROTOCOL_VERSION` carries the crate version, so a 0.7.2 client will
not attach to a 0.7.1 daemon. Run `mars upgrade --yes` after installing.

## 0.7.1

Rover grows a desk. 0.7.0 put your running sessions on a phone, which is the right
answer to "has it stopped" and the wrong shape for "now help me with it" — one column,
one thumb, and a design budget spent entirely on not having room. This release gives
the same sessions a second shell built for a screen with a keyboard: every paired
session down the left, one workspace in the middle, and Rover itself on the right,
all visible at once. Same bridge, same protocol, same components — a different frame.

It is one link. `mars pair` prints an address that opens the phone column on a phone
and the desk on anything with a pointer, so nobody has to know which URL they wanted.

### Added

- **The desk — Rover on a screen with a keyboard.** Three panes that do not move:
  a machine-wide, read-only rail of every paired session on the left; the centre
  owning exactly one workspace, in either of its two forms — the live terminal you
  type in, or the timeline of what the agent did in it; and Rover's own chat on the
  right, narrating rather than transcribing. The phone's `fleet → mission →
  workspace` depth was a space constraint wearing the clothes of a conceptual one;
  with room, all three are simply on screen. Nothing here re-implements a surface —
  the timeline, the brief strip, the file explorer and the chat are the phone's own
  components in a different frame, because a second desktop copy of any of them is a
  second copy that drifts.
- **One address, three outcomes.** `/rover` used to be one of three URLs the reader
  was expected to choose between, and a link printed by `mars pair` had to guess the
  reader's hardware at the moment it was printed. It now decides for itself: nothing
  paired yet gets the connect screen, a coarse pointer on a small screen gets the
  phone, and anything else gets the desk. Pointer first, width only as a tie-break —
  the question is not "how wide" but "what is driving this", and a tablet has plenty
  of exactly what the phone shell spends its budget working around. `/desk` and
  `/rover` still force one by name, and that choice is remembered, because somebody
  who opens `/desk` on a phone meant it.
- **The breadcrumb opens instead of teleporting.** Pressing a crumb used to navigate,
  so the trail took you out of the screen you were reading before you had seen what
  else was on offer, and there was no way to look without going. A crumb is now a tap
  that opens everywhere that step can reach — up a level, or sideways to another
  session or workspace — and each row commits on a hold. That is the app's own rule,
  tap reads and hold commits; the trail was the one surface disobeying it. Changing
  session or workspace is one gesture rather than climbing to the parent and diving
  down another branch.
- **`mars pair --desk`** aims the printed link at the desktop shell, and
  **`mars pair --open`** opens it here, already paired.
- **`mars pair --all` and `mars qr --all`** offer the whole machine rather than one
  session. A token has always been host-wide, so this grants no access the link did
  not already carry — it says the person who ran it MEANT to share the machine, and
  the client adopts every session instead of making somebody find and tap each one.
  The two readings had different blast radii and produced an identical-looking link.
- **`ClientFrame::NewAgent`** — open a terminal and start a coding agent in it.
  Distinct from `NewTerminal` because the two promise different things: a terminal
  is ready when it exists, an agent pane is not ready until a line has been written
  into a shell that is actually reading, and the host owns that wait.
- **A brief can be archived**, and a brief now leads with its idea rather than with
  its rulings.

### Fixed

- **A browser tab no longer garbles the session.** `ui::render` writes the size of
  every pane's PTY, which was safe while there was one render target and "the size I
  am drawing at" and "the size the session is" were the same fact. A mirror made them
  two facts and left one variable, so the two targets resized the panes against each
  other on every frame. A shell prompt shrugs that off; a full-screen TUI re-lays-out
  on each SIGWINCH and emits diffs against a width that already moved, which is why
  agent panes turned to confetti while shells only looked slightly wrong. The session
  renders once into a grid that belongs to no target — tmux's arrangement — and the
  target you are typing in decides the size. A mirror is told the real size so it can
  fit the whole screen rather than show the top-left corner of one.
- **Resizing a browser stopped reporting the session as ended.** Re-mirroring drops
  the previous connection, whose reader dutifully announced `mirror.gone` to a page
  that had merely been resized. Only the current mirror reports a death now.
- **Dead render targets are collected.** `FrameWriter::flush` swallowed write errors
  and returned `Ok`, so closed browser tabs stayed in the mirror list forever and
  were drawn to on every frame.
- **Two machines are no longer the same machine.** The host id was derived from
  `$HOSTNAME`, which is unset on macOS — so every Mac fell to the same `lan` fallback
  and every session called `mars-dev` was indistinguishable from every other one. The
  client groups paired rows by host and shares a token and an endpoint across a
  group, so that grouping spanned MACHINES: one machine's sessions could be silently
  repointed at another machine's bridge, and it looked like success. The id is now
  minted once into `~/.mars/machine-id`, because a value that is derived is a value
  that can change.
- **The pairing link has one builder.** `mars pair` and `mars qr` each grew their
  own, and the divergence was not cosmetic: the QR's copy minted a token the bridge
  had never stored, so every scan was refused.
- **The LAN door is only offered when there is an app behind it.** A LAN link is a
  page URL, and without a built bundle the bridge answers every path with its own
  placeholder — so the code scanned, the page loaded, returned 200, and was not
  Rover, which reads as the app being broken rather than as nothing having been
  built. Doors are printed in the order they actually work from where you are
  standing, and the LAN one is simply absent when it cannot work.
- **A blocked tunnel says so instead of blaming ngrok.** A network that filters by
  SNI returns a plaintext redirect, which is a perfectly good HTTP response and
  reads exactly like a tunnel whose agent has died — so the advice was "restart it",
  which loops forever. The bridge stamps a header only it sends, which is what makes
  the probe conclusive.
- **A token is refused out loud**, and `mars attach` uses the same link the browser
  does, so the two cannot disagree about what a session is called.
- **The conversation window stopped spending itself on harness noise.** Claude Code
  files `<system-reminder>` injections as ordinary user messages, so three of the six
  rows in an agent pane's window could be reminders and slash commands. Filtered, and
  the filter discriminates: a message that merely begins with a slash is still a
  message.
- **A renamed conversation is finally visible.** The title was read from the first
  64 KB of a transcript, and a transcript is an append-only log — so its head holds
  the name the conversation was born with and can never hold a later one. On a long
  session `/rename` was invisible forever. The tail is read instead, and a name a
  person set now outranks the model's generated one regardless of which came last.
- **A failed read no longer reports silence.** "No file for this id" and "the file is
  right there and could not be read" were answered identically, and the reader was
  told the agent had not spoken when the truth was that we could not look.
- **The picker admits when it widened.** When no conversation matches the workspace,
  it offers every conversation on the machine — the right fallback, since a
  wrong-looking list is choosable and an empty one is a dead end wearing an
  explanation — but it now says so, and each row shows which project it came from.
  The timeline also names the conversation it is showing, and flags it when the
  transcript's own directory disagrees with the workspace's.
- **The memo archive is scoped to its session**, and fails closed when unsure.

### Known limitations

- **The LAN route is a development path, by decision.** The tunnel is the door: it
  works from anywhere and needs nothing configured. Serving the app straight off your
  machine requires a locally built client on `MARS_WEB_DIR`, because the hosted app is
  https and a page served over https may not dial `ws://192.168.x.x`. Rather than
  advertise a door most readers cannot open, the LAN one now appears only when it
  works and is silent when it does not.
- **Structured intents are recorded, not executed.** `run` and `jump` from the client
  land in the worklog and wait for the daemon to grow a JSON action sink. They are
  never silently dropped.

### Note

`SESSION_PROTOCOL_VERSION` carries the crate version, so a 0.7.1 client will not
attach to a 0.7.0 daemon. Run `mars upgrade --yes` after installing.

## 0.7.0

Mars grows a second head. A long agent run doesn't need you at the keyboard — it needs
you to notice when it stops — so this release puts your running sessions on your phone,
and gives the machine a manager that watches them while you're away and reports in plain
English when you come back. Everything the phone can do is something you press; nothing
acts on its own.

### Added
- **Name the workspace you are working in.** A workspace called `terminal 3` that has
  spent the morning on a migration tells you nothing from a phone. Three things can now
  rename one, and none acts alone: a rename row in Rover's side menu for the workspace
  you are standing in, a `rename` card Rover chat can offer, and — after each manager
  run — a suggested name on the workspace's own pane, adopted with one press. Taking a
  suggestion and dismissing it are the same act: both are recorded against the
  workspace, so it does not come back until the manager has a *different* name to
  propose. Nothing measures "divergence"; a different name is what divergence means.
- **Workspaces have a durable id.** `<unix-secs>-<token>-<directory>`, minted when the shell is
  spawned and carried across `mars reboot` in the restore manifest. Per-workspace files
  — the manager's summary, a conversation gist — are named after it instead of the
  pane's runtime handle, which is a counter that restarts at zero in every daemon. A
  reboot that dropped a middle workspace used to shift each of those files onto its
  neighbour, silently.
- **A tunnel is verified before you are handed a QR.** `mars pair --check` and
  `mars pair --link` fetch the public URL from outside and require this bridge's own
  header in the answer. ngrok's local API reports the agent's belief, so a tunnel whose
  edge session has died still lists a healthy URL — the state that looks fine at the
  desk and unreachable from the road. A failed probe is reported, never acted on: a
  reply proves the path, a silence could be this laptop's own network.
- **Rover — your sessions on your phone.** `mars pair` prints a QR; scan it and the
  sessions on that machine are readable from a pocket. There is no account and no cloud
  service holding your data: the code carries a one-time link to *your* daemon over a
  tunnel that closes when you stop the bridge. You get the **Mission Briefing** in the
  mission-control voice, a **board** of every workstream with a plain-English "why" under
  anything that failed, and **live panes** with real scrollback — answer a `[y/N]` with a
  button, type a line, or drive a TUI with an on-screen arrow pad. URLs and commands the
  agent printed become tappable chips that copy cleanly, because selecting text on a
  phone terminal is miserable. `mars pair --check` reports what is set up and what isn't,
  with the fix for each, rather than failing quietly.
- **One pairing covers the host.** Every session on that machine appears in the fleet
  list and you switch between them without re-scanning — one port, one tunnel, one token,
  with each phone routed to the session it asked for.
- **Rover chat.** Ask about the machine in plain language ("why did the build fail?").
  It is a real Claude Code session that reads the repo and the panes, so the answer is
  what is actually true rather than a fluent guess — and it can *offer* to act: open a
  file, start a workspace, run a command, write a note. Each offer is a card you press.
  The agent behind it is **read-only by construction**; every effect is a proposal.
- **A manager agent.** Between your visits it reads what the panes did, writes a mission
  briefing and short **memos** — a stuck deploy, a credential about to expire — and scores
  its own runs. Memos are assignable: point one at a worker and it starts on the job.
  `mars manager` runs a turn on demand; `agent.enabled` is the off switch.
- **`mars reboot`.** Bring a session back on the binary that is on disk *now*, restoring
  each workspace's directory and resuming the coding agent that was in it — so shipping a
  new build no longer means losing the desk you were working at.
- **`SECURITY.md`.** What a pairing token can do, what someone without one cannot, and the
  rule that governs the rest: text an agent reads is untrusted input, and the human press
  is the trust boundary.

### Changed
- **The AI, SSH and theming features leave beta.** The `?` ask flow, agent-proposed
  `RUN:`/`TYPE:` directives, refactors, triage, watch summaries and the away digest; the
  SSH broker (`mars ssh`, `mars keyd`, the fleet view, the remote installer); and the
  color themes have all been through enough releases to be part of the product rather
  than an experiment. The posture is unchanged: the agent is an assistant, not an
  authority, destructive actions stay gated, and you should still read what it proposes.
  **Rover and the Windows port are the only beta surfaces left** — both are the
  least-travelled paths here, and Rover's worst failure (a laptop that closed while you
  were out) is the hardest to test.
- **The bridge follows the session, not the process.** It resolves through the session's
  durable directory, so a rename or a daemon restart no longer strands a paired phone —
  and it upgrades itself in place, with nothing above it to drift out of date.
- **The manager view is computed on request** rather than stored, which removes the whole
  class of stale-index and concurrent-writer bugs that a cached view invited.
- **Session artifacts live in `~/.mars/sessions/<id>/`**, keyed by id rather than name, so
  renaming a session no longer orphans its history.

### Security
- **The agent cannot rewrite its own standing orders.** `run.sh` denies it the tool, Mars
  compares each instruction doc against the built-in before every tick and refuses to run
  on unblessed drift, and a doc claiming a version we did not write is replaced rather
  than trusted.
- **Agent-authored strings can no longer reach a shell.** A restored conversation id is
  validated rather than escaped; a memo whose *filename* is not a name is never turned
  into a card; and the phone refuses to type a path that is not a path.
- **Assigned workers cannot edit what executes without being run** — build scripts, CI
  workflows, git hooks, manifests, and `.claude/**`.
- The pairing token is compared in constant time, stored `0600`, and rotated by
  `mars serve --reset`; model spend has a ceiling; and the filesystem surface caps writes
  and refuses anything outside `$HOME`.

### Fixed
- **A reboot no longer restores the wrong conversation.** An agent pane with a known id
  resumes exactly that thread; where no id was captured, at most one pane per directory
  falls back to `--continue`, and the rest come back as bare shells. Three panes in one
  repo used to resume three copies of a single conversation and silently lose the other
  two — and a wrong conversation looks exactly like a right one.
- **Each phone sees only its own session's memos and briefings.** The manager is one agent
  across many sessions, and its view used to aggregate them.
- **Every quit leaves a death note**, so a session that vanished can say why.

## 0.6.0

Mars becomes usable with the mouse without ever punishing the keyboard: the bottom
bar and navigator turn into real, clickable, hover-lit surfaces, and mission control
gains a host-health readout.

### Added
- **Clickable, hover-lit chrome.** The bottom-bar hint chips are now real buttons,
  routed through the same `run_action` funnel as chords — so the confirm gate and
  frecency apply to a click exactly as to a keystroke. They **lighten on hover** and
  **recess when pressed**, and every click **flashes the chord it stands for**
  (`↦ C-x C-s`) — the mouse as an on-ramp to the keyboard, not a replacement. Tabs,
  command/workspace/tree rows, and dropdown rows all light on hover too.
- **Navigator preview.** A click in the file navigator now mirrors keyboard
  navigation: it highlights the row, keeps focus in the tree, and **previews the file
  into one reusable tab** — exploring a directory swaps that tab instead of piling up
  a dozen. The first edit **pins** the tab (VS Code's italic-tab rule), so the next
  click starts a fresh preview. Clicking a **pane** focuses it, and the **wheel scrolls
  the terminal under the pointer** — the navigator is no longer a keyboard-only trap.
- **Host-health line in SPACES.** The top of the SPACES panel shows session **uptime**,
  1-minute **load**, host **memory %** (smoothed over a few minutes), **free disk** on
  the working dir, and **GPU memory %** on machines with `nvidia-smi`. Any probe the OS
  can't answer is dropped, so the line self-trims. Probes live in the platform
  abstraction layer; the GPU poll runs off-thread so it never hitches the UI. Gated by
  `health_line` (default on) and `health_sample_secs`.
- **Tab hover shows workspace status** (`build · running`), and a **tooltip** surfaces a
  clipped tab's full name.

### Changed
- The redundant idle **control row** at the very bottom is gone — its commands lived on
  the status bar already, and clicking its empty space silently opened the command bar
  with no visual cue. The status bar's chips are the real, visible buttons now.
- The **Terminal** bar carries only what makes sense from a shell — `commands`, `warp`
  (`C-t`), and `editor` (`C-g`, now a real clickable target) — dropping the low-value
  `type to shell` reminder and surfacing space-warp.

## 0.5.2

Syntax highlighting — on by default, and built to never get in the way — plus a
smoother first run and sharper agent context.

### Added
- **Syntax highlighting (on by default)** — code in editor panes colorizes against
  the active theme. It runs on a **background worker** with a per-buffer cache, so the
  render path never blocks: a file paints plain instantly, then colorizes
  line-by-line as the worker delivers (the visible window first). Colors are
  synthesized from the theme palette, so switching themes restyles code too. Toggle
  per session with `C-x C-h` or the **Syntax highlighting** entry in the command bar;
  `syntax_highlight = 0` starts it off.
  - **Edits stay smooth.** The cache updates in place (never cleared, so nothing
    flashes to white), and Enter/Backspace **splice** the cached colors so they travel
    with their characters instead of shifting out of alignment. A debounced full
    reparse (`syntax_recolor_ms`, default 150ms) catches up once typing pauses.
  - **Languages**: syntect's bundled grammars plus a **bundled TypeScript** grammar
    (`.ts`/`.tsx`/`.mts`/`.cts` — syntect ships JavaScript but not TS). Drop a
    `.sublime-syntax` in `~/.mars/syntaxes/` to add more, no rebuild.
- **`mars setup`** — how to get a free API key (Groq or Gemini) and wire it in, with a
  live status line. The same guidance now appears at every no-key moment: after
  `install.sh`, from headless commands that need a key, and as a dismissible notice
  when the editor launches unconfigured.
- The **English→shell translator** now sees an `ENV` line (shell, OS, working
  directory), so it fits commands to your environment — macOS BSD vs GNU tools, `brew`
  vs `apt`, and the right shell syntax.

### Changed
- **Away/watch verdicts** name the process's **exit code** and how long it had been
  quiet; **explain-failure** ("why did this fail?") now includes the failing command
  and its exit code; **cursor-insert** tells the model the buffer's language — so each
  reads the situation it's actually in.
- **Closing a clean (unmodified) editor pane skips the confirmation** — only unsaved
  work asks. Opening a file from the **navigator opens a new tab** rather than
  replacing the current pane.

## 0.5.1

Themes, editor polish, and observability. The look is now fully tokenized, so a
color theme repaints the whole UI at once — plus a batch of editor-feel refinements
and richer `llm-stats`.

### Added
- **Color themes (beta)**: every colored cell resolves through one of 17 semantic
  tokens (accent, info, danger, text, border, surface, …), so a theme repaints the
  **whole** UI at once — panes, overlays, the terminal canvas, reading-mode, the
  splash, and the mission briefing (whose MARS wordmark takes the theme's accent).
  Four bundled themes: **Mission Control** (default, unchanged), **Eclipse** (bold
  electric high-contrast), **Paper** (warm light), **Hacker** (green-on-black). Pick
  one from the **Theme ▸** submenu in the command bar (applies live), or with
  `mars theme <name>` (recorded in `~/.mars/config.json`); `mars theme list` shows
  them. The picker reads live from disk, so a token→color JSON you drop in
  `~/.mars/themes/` just appears. A colored theme paints a solid background
  everywhere; the default honors the terminal's own background; `opaque_background = 0`
  forces transparency under any theme. Terminal panes follow the theme's base fg/bg
  while a program's explicit colors pass through. Custom `theme_*` tuning knobs still
  override per token, so existing customizations are untouched.
- **Current-line highlight** — a subtle tint on the cursor's row
  (`highlight_current_line` / `current_line_bg`).
- **Passive matched-bracket highlight** — the bracket at the cursor and its match
  render bold-accent.
- **Markdown reading-mode** — a read-only, reflowed view (tables, wrapping) capped
  at `reading_width` (default 90 cols) and centered; skin in a clay → sandstone →
  light-teal hierarchy; the wheel scrolls the document.
- **Live elapsed on the workspaces board** — a running workstream shows a
  seconds-precision counter (`4m 12s`) that ticks while the bar is open.
- **Navigator: `Ctrl+Space` on a folder re-roots into it** (descend — the mirror of
  `../`), and dotfiles now show by default (`.` still toggles).
- **`mars config`** — show the global config file and its contents.
- **`llm-stats` gains `--json`** (scriptable: rows + a per-day series), **`--daily`**
  (a day-by-day token-trend chart), and **`--since 7d`** (a trailing window; also
  `12h`, `30m`).
- The space-warp panel has a `@ · go to the navigator` row.

### Changed
- **Config moved to `~/.mars/config.json`** (alongside worklog/briefings/logs),
  replacing the project-local `.mars` rc — same `env`-override schema, now with a
  `theme` field. The real environment still wins.
- The mouse wheel scrolls the **viewport** in a normal editor and the **document**
  in reading-mode (was moving the cursor / a no-op).
- The space-warp WARP panel uses neutral grey/white chrome instead of teal.

### Removed
- The red ● REC status-bar chip (LLM logging is a persistent config state now).

## 0.5.0

The monitoring release: MARS watches the whole fleet and tells you what needs
you. A workspace ledger records every command's outcome, an ambient monitor
turns that into a needs-you-first board, and the command bar becomes mission
control — a workspaces board beside the launcher, one status bubble per
workstream, a plain-English summary on demand. Plus a termimad-powered Markdown
reading-mode, a unified space-warp navigation grammar, and a calmer, quieter UI.

### Added
- **Workspace ledger (Movement 1)**: OSC-133 command-boundary capture records an
  exact per-command entry — cwd, the command that ran, its exit code — into a
  Notice-shaped ledger, and a tier-0 deterministic engine reaches verdicts from
  it with zero model calls. This is the substrate the monitor reads.
- **Ambient workspace monitor**: the fleet's state surfaces without arming
  anything. Every workstream is ranked needs-you-first — blocked ⏸ and failed ✗
  at the top, then running, done, idle — so "anything need me?" is answerable at
  a glance.
- **Workspaces board in the command bar**: the bar splits into a workspaces
  board (reach it with ←) beside the commands launcher (→). The board is a
  full-height titled box; the empty sky below the list fills with a still,
  dim starfield, and each workstream carries a wrapped, plain-English status
  line with a teal rail.
- **On-demand summary** (`s`): select a workstream and pull a one-line "what is
  this doing?" — a single low-tier model call, guarded against excess firing
  (one in-flight at a time + a freshness gate), with a deterministic fallback
  when no API key is set.
- **Consistent status bubbles**: one ● bubble per surface, colored by state
  (amber = blocked, red = failed, green = running, teal = done, grey = idle),
  in both the tab bar and the board — position and color, never glyph soup.
- **Space-warp navigation** (`C-t`): one directional grammar walks the whole
  workspace — arrows / `hjkl` step between panes and spill into the adjacent tab
  at the edges, `1`–`9` jump to a tab, `z`/space zoom, `|`/`-` split, `d` close,
  `x` swap, `@` jumps to the navigator. Inside travel mode every verb is a bare
  key. A titled, teal-bordered WARP box shows the live grammar.
- **Markdown reading-mode**: toggle any editor pane into a read-only, reflowed
  document — real wrapping, tables, nested lists (via termimad) — dressed in the
  MARS palette (teal headings, accent bullets, lightened-teal code). The title
  shows a position %, and the document scrolls with the editor's own motion
  grammar (↑/↓ and `C-n`/`C-p` by line, `⌥↑`/`⌥↓`/`⌥v`/PgUp/PgDn by page,
  `M-<`/`M->` to the ends), clamped exactly to the rendered length.
- **Navigator dotfiles**: `.` toggles hidden files in the navigator so the
  important things in hidden folders are reachable (knob `tree_show_dotfiles`).

### Changed
- **The command bar is a board, not a list**: needs-you-first ranking, honest
  per-row content (verdict · command · exit; "summarizing…" while a summary
  runs), and a padded, teal-railed summary section.
- **Informative workspace names**: the tab bar shows "terminal N" and filenames
  instead of bare numbers, and idle tabs recede to grey.
- **A calmer sky**: the workspaces starfield is a still, dim scatter — no
  twinkle, no drifting comet, and therefore zero idle repaints while the bar is
  open.

### Removed
- **The hand-rolled Markdown prototype**: termimad reading-mode won the A/B, so
  the older line-aligned renderer and its `markdown_engine` knob / `m` engine
  toggle are gone.
- **The top-right status counter (beacon)**: status now lives in the tab labels
  and the board, not a corner tally.

### Fixed
- Idle terminals no longer render green (Running) — the verdict gates on recent
  output, so a quiet shell reads as idle.
- Markdown code color lightened (dark teal was near-invisible on a dark
  background); emphasis carries a warm color so italics read even on terminals
  that don't render the italic attribute.
- The reattach briefing keeps its deterministic report when the LLM enrichment
  call fails, instead of blanking.
- Resilient model-tier ring: tiers hold a list of models and rotate off retired
  ones, so a decommissioned model name no longer stalls a tier.
- Packaging: ship `src/tiers_default.json` in the crate `include` list so a fresh
  `cargo install mars-terminal` compiles (it's embedded via `include_str!`).

## 0.4.0

The mission-aware release: reattaching becomes a save-state restore narrated by
mission control, the assistant gains a configurable voice, and the work journal
starts carrying outcomes, not just verdicts.

### Added
- **Mission Briefing**: reattach to a session where things happened and the
  screen boots up like a console coming online — the MARS wordmark, a mission
  clock (`T+ HH:MM:SS`) and a status ribbon (`✗2 ⏸1 ✓3`), then a plain-English
  situation report in the mission-control voice that types itself in behind a
  cursor ("Welcome back, captain. The trainer went down at epoch 3 — CUDA OOM,
  needs a smaller batch before you relaunch. The build came home green."),
  then a systems-board manifest of every workstream (failures first, then
  blocked ⏸, done, running) with a left severity stripe and a "why" line
  (cwd · exit · error) under anything that failed. A long run that finished
  clean earns a ★ and renders in teal; the briefing closes with a one-line
  sign-off. Each briefing is logged, so the next return reports progress
  against the last ("the OOM you were chasing is still red"). The prose is one
  low-tier call that streams into an already-on-screen frame — zero perceived
  latency — and any key resumes exactly where you left off. Shows only when
  something happened. Knobs: `mission_briefing` (2 = full screen [default],
  1 = one-line notice, 0 = off), `mission_briefing_animate` (boot-up vs.
  instant, for thin SSH / reduced motion), `mission_briefing_type_ms`
  (typewriter speed).
- **Goal tracking**: when you detach, the agent captures what you were working
  toward (from the live panes + recent journal), so the reattach briefing
  reports progress against it — "you were trying to get the auth test green;
  it's still failing." Knob `goal_tracking` (default on).
- **Verdict triage ladder**: watch verdicts now escalate one way — free
  deterministic heuristics (exit codes, error/blocked/progress tail shapes),
  then ONE batched low-tier model call for ambiguous rows only. A mars with no
  API key at all now produces deterministic verdicts instead of silence, and
  the report renders instantly with model text streaming in afterwards
  ("telemetry coming in").
- **Auto-watch**: panes that stay busy past `watch_min_active_secs` (10s) are
  watched automatically — the fleet reaches verdicts without arming anything.
  The pane you're looking at is never summarized. A long run that finishes
  clean now surfaces as a win (teal ★), not just failures. Knob `auto_watch`.
- **Blocked verdicts**: a pane waiting on your input is its own class (⏸),
  sorted right after failures in notices and the report.
- **Persona**: the assistant speaks in a configurable voice
  (`~/.mars/persona.md`, "Open persona" in the command bar) — default: mission
  control addressing the ship's captain, in plain sentence case. Style only: it
  structurally cannot change what the agent does. Empty file turns it off.
- **Outcome-carrying work journal**: watch records now include cwd, the
  command mars ran, the exit code, and a redacted error excerpt on failure —
  the substrate for failure→fix recall. Journal self-compacts
  (`worklog_max_lines`).
- **AWS Bedrock + Azure OpenAI/Foundry**: MARS now speaks to enterprise model
  gateways. Set `AWS_BEARER_TOKEN_BEDROCK` (+ `AWS_REGION`) to use any Bedrock
  model through the Converse API, or `AZURE_OPENAI_API_KEY` +
  `AZURE_OPENAI_ENDPOINT` (+ `MARS_AZURE_DEPLOYMENT`) for Azure. Bearer/api-key
  auth only — no AWS SigV4, so the single static binary stays dependency-light.
  Both slot into the provider cascade (rotation + tiering) and work over the ssh
  broker with the key never leaving home. (Bedrock is non-streaming for now.)
- **Open tuning knobs** joins the command bar.

### Fixed
- **`mars ls` summaries were often blank, stale, or rambling**: the column read
  files only a fire-and-forget LLM call writes, so a skipped or failed call left
  it empty — and a days-old, verbose model verdict could show as if it were
  current state. Now every headline tier is age-gated (a stale line ages out),
  rambling verdicts are trimmed to their first clause, and a deterministic floor
  (`dir · command · ago`) keeps a live session's column from ever going blank —
  no LLM call required. While a fresh summary is being generated at detach, the
  column shows `…summarizing…` until it lands. The detach-time capture also no
  longer loses to a concurrent watch summary.
- **The reattach briefing never appeared after a normal detach**: the intended
  `C-x C-c` quit-detaches path didn't snapshot session state, so the save-state
  restore had nothing to diff against. Only an accidental disconnect armed it.
  Now both do.
- **Auto-watch flooded the journal with "user quit"**: a clean shell exit is the
  user leaving, not work — it's now silent, so the briefing and `mars ls` stop
  narrating lifecycle noise.
- Two panes concluding while detached no longer lose one verdict (the pending
  trigger queue was a single slot).
- Translate calls now actually route through their intended model tier (the
  task tag said "shell", the tier map said "translate" — nobody won).

## 0.3.3

### Added
- **Copy that works over ssh (OSC 52)**: every copy — editor kills, `C-c`,
  terminal mouse selection — now also emits an OSC 52 escape to the real
  terminal, so text copied inside a remote mars session lands on the clipboard
  of the machine you're sitting at. (Previously the daemon wrote to the remote
  box's clipboard, which over ssh is the wrong machine — usually a headless one
  with no clipboard at all.) Requires a terminal that supports OSC 52: iTerm2
  (enable "Applications in terminal may access clipboard"), kitty, WezTerm,
  Alacritty, Ghostty. macOS Terminal.app does not support it.
- **`mars killall` is now the reset button**: gracefully ends every session
  (autosaving), force-kills unresponsive daemons and the key broker, shuts down
  lingering ssh ControlMasters, and sweeps every stale socket. Memory files
  (command memory, worklog, denylist) are untouched, and it no longer starts a
  new session afterwards.

### Fixed
- **Reconnecting no longer breaks the agent tunnel**: reattaching while the ssh
  ControlMaster was still warm deleted the live forwarded socket (the sweep ran
  unconditionally) and the re-requested forward was a mux no-op — leaving the
  remote agent with "no API key". The sweep and the forward request now only
  run on a fresh connection; a reused master keeps its working tunnel.

## 0.3.2

### Added
- **`mars ssh` lands in a mars session**: instead of a bare login shell, you
  arrive inside a remote mars session — the most recent live one, or a fresh
  `main` — with the auth tunnel exported to the session daemon and every shell
  it spawns. Detaching (`C-x C-c`) ends the ssh and returns you to your home
  terminal, tmux-style. Plain `ssh` remains the way to get a bare shell.

## 0.3.1

Hardening release: `mars ssh` now recovers from the leftovers of a dead session
instead of failing on them.

### Fixed
- **Stale auth-socket sweep**: a previous session's leftover
  `/tmp/mars-auth-<uid>.sock` on the remote made the reverse tunnel fail to bind
  (with a confusing double password prompt). The ssh prelude now removes it before
  the forward is requested, and the remote side unlinks a dead socket when it finds
  one — no `sshd_config` changes needed.
- **Honest install detection**: the "[mars] not installed here" nudge checked
  `command -v` under sshd's bare non-login PATH, so a cargo-installed mars was
  reported missing on every connect. The check now probes `~/.cargo/bin` and
  `~/.local/bin` directly.
- **No dead-tunnel pinning**: a remote mars that finds a dead auth socket now falls
  back to its normal provider chain instead of sending every agent call into an
  unreachable broker.
- **Cross-uid socket discovery**: the forwarded socket is named with the home
  machine's uid (a Mac's 501), which rarely matches the remote's (Linux's 1000) —
  the remote now scans for any live `/tmp/mars-auth-*.sock` instead of guessing by
  its own uid, so the agent works in shells without `MARS_AUTH_SOCK` exported
  (cron, plain ssh, nested sessions).
- **Honest tunnel status**: `mars ssh` opens the remote shell with
  `[mars] agent tunnel ready` (or a warning if the forward failed) — a working
  connection is no longer indistinguishable from plain ssh.
- **ControlMaster keepalives** (`ServerAliveInterval=30`): a master whose TCP died
  (laptop sleep, network change) exits on its own instead of answering `-O check`
  and then breaking the next connection with "Broken pipe" + a surprise password
  prompt.

## 0.3.0

Agent quality-of-life batch: streaming, a work journal, and a memory subsystem you
can rip out.

### Added
- **Streaming replies**: agent answers render token-by-token in the ask panel
  (SSE for OpenAI-compatible and Anthropic providers), with reasoning-model
  `<think>` blocks stripped incrementally so they never flash on screen.
- **Work journal + mission**: watch-mode frame summaries are logged as work
  snapshots (`~/.mars/worklog.jsonl`); a low-tier model periodically infers the
  session's mission, which `mars ls` shows as the summary column and reattach
  opens with a "Where you left off" briefing.
- **Unified `mars ls`**: local sessions and fleet hosts in one numbered table with
  a shared open prompt; remote agent calls self-report host + session so status
  stays fresh.
- **Model cascade, completed**: rotation across keyed providers on rate limits and
  one-step escalation to a stronger tier on low-confidence answers.
- **Memory hygiene**: secret redaction (credential prefixes, `password=`-style
  values, URL credentials, a user-editable `~/.mars/denylist`) on every line
  bound for a prompt; recency/cwd-weighted retrieval; in-editor actions to open,
  inspect, and clear the command memory.
- **Deletion-proof memory seam**: the whole retrieval subsystem sits behind a
  default-on `memory` cargo feature; `cargo build --no-default-features` yields a
  fully working memory-free terminal.
- **Prompts as Markdown**: every model-facing instruction lives in
  `src/prompts/*.md`, embedded at compile time — editable without touching code.
- **Command bar overhaul**; `quit` now detaches (with `killall` for a hard stop).

### Fixed
- Mouse-wheel scrollback now reaches full-screen terminal apps (Claude Code, less,
  vim): wheel events are forwarded in the app's own mouse protocol, or translated
  to DECCKM-aware arrow keys on the alternate screen.

## 0.2.0

The first substantial release since 0.1.0 — remote agents, a unified terminal
composer, reattach briefings, and a top-to-bottom ergonomics pass.

> **Beta:** the AI/agent features and the SSH/remote path are new and still being
> hardened. The core editor, multiplexer, and sessions are stable.

### Added
- **SSH broker** (`mars ssh <host>`, `mars keyd`) — **beta**, still being hardened:
  your LLM key stays home and is
  served to remote boxes over the reverse-tunneled socket, so the agent works on a
  host that has no key on it. `mars ssh` auto-starts the home broker and drops a
  self-contained `install.sh` on the remote (rustup + `cargo install`, honest Windows
  error) so a fresh box is one command from running Mars.
- **Fleet view**: `mars ls` lists recent hosts with an interactive `→ ssh:` prompt
  (ordinal / name / unique-prefix resolution).
- **Away Digest** (`C-x g`): a duration-anchored briefing of what happened while you
  were detached — runs finished, shells that exited, files that changed.
- **Unified terminal composer** (`Ctrl+Space` in a terminal): one shell-first surface
  with the red inline overlay AND a ↑/↓ menu of Mars commands. Enter runs your typed
  command; arrow into the menu to run an action instead. `!` forces pure shell, `?`
  asks the agent.
- **Terminal mouse copy**: drag-select to the system clipboard.
- **Watch a pane** (`C-x w` / `C-t w`): summarize a terminal when it goes quiet or
  exits, even while you're detached.
- Nested `mars <file>` inside a session opens a new tab instead of a nested Mars.
- **Space warp** (`C-t`): renamed travel mode, with a `T` verb to open a terminal tab.
- **Mission control** — the command bar (`Ctrl+Space` / `M-x`) is now named mission
  control on every teaching surface (start screen, help, menus).
- **Navigator** — the file sidebar (`C-x C-f`, or `@` in mission control) is renamed Navigator
  and now surfaced on the start screen and as a searchable menu row with its shortcut.

### Changed / fixed (ergonomics)
- **No orphaned shells**: closing a pane/tab now reaps its PTY (kills the child) and a
  live terminal inside prompts for confirmation first.
- **Motor-slip guards**: space-warp `d`/`q`/`0` (destructive keys next to navigation)
  confirm before closing.
- **`C-g` cancels the command bar** from every submode (was silently swallowed).
- **Honest hints**: `binding_for` teaches only chords the terminal can actually send
  (universal over kitty-only ⌘/`C-|`; canonical over aliases) — Save shows `C-x C-s`,
  Search `C-s`, Split `C-x 3`. Reattach/notice hints are mode-aware.
- **Durable failures**: autosave errors go to the persistent notice queue, not the
  status line the next keystroke wipes.
- `Ctrl+Space` opens the command bar from every mode (space warp, time-travel, tree).
- A plain terminal click no longer clobbers the clipboard; scrollback offset reflects
  real history depth.
- Idle SSH sessions no longer flush no-op redraws (latency fix).

## 0.1.0

Initial release: non-modal Emacs-compatible terminal editor, command bar, built-in
LLM agent, tmux-style persistent sessions.
