# Rover — your sessions, off this machine

Long agent runs don't need you at the keyboard. They need you to *notice* when something stops.

Rover is a browser client for the Mars sessions already running on your machine. Pair once and the
work you left behind is readable from somewhere else — with enough control to answer a prompt, run
a command, or point a worker at a problem without coming back to this terminal.

It has **two shells from one link**: a column built for one thumb, and a three-pane desk built for
a keyboard. The link decides which you get; see [Two shells](#two-shells).

There is no account and no cloud service holding your data. The QR carries a one-time link to
**your** machine, over a tunnel that closes when you stop the bridge.

- [What you need](#what-you-need)
- [Setup](#setup)
- [Linking Claude Code](#linking-claude-code)
- [Two shells](#two-shells)
- [Using Rover](#using-rover)
- [Rover chat](#rover-chat)
- [The manager agent](#the-manager-agent)
- [Keeping the same link](#keeping-the-same-link)
- [Security](#security)
- [Troubleshooting](#troubleshooting)
- [Reference](#reference)

---

## What you need

| | Why | Without it |
|---|---|---|
| `mars` built with the `web` feature | the bridge lives behind it | `mars pair` exits telling you to rebuild |
| **ngrok** + a free authtoken, or **Tailscale** | the public address your phone reaches ([which one](#how-your-phone-reaches-a-machine)) | pairing works on your LAN only |
| **Claude Code** (`claude` on PATH) | Rover chat and the manager agent | terminals and the board still work; the agent parts stay dark |

Claude Code is optional. Rover is a useful phone terminal without it — you just don't get the
conversational agent or the written briefings.

```bash
cargo install mars-terminal --features web --locked
```

Use `--locked`. `cargo install` re-resolves dependencies and ignores the lockfile unless told not
to, so without it you may build against versions nobody tested.

---

## Setup

### 1. Preflight

```bash
mars pair --check
```

It reports what is set up and **the fix for each thing that isn't**, rather than failing later and
quietly:

```
  Rover · preflight

  bridge
  ✓ session       mars-dev
  ✓ ngrok         3.39.10
  ✓ authtoken     configured
  · stable URL    not set — the QR changes on every restart. Reserve a free domain at
                  dashboard.ngrok.com/domains, then: mars pair --domain <name>.ngrok-free.dev

  manager
  ✓ claude        2.1.225
  ✓ can run       on your subscription (API key ignored)
  · agent         off
```

`✓` is ready, `✗` is broken and carries its fix, `·` is a deliberate skip — something optional you
have not turned on. Only `✗` blocks pairing.

The line worth reading twice is **`can run`**. It runs one tiny real query, because a `claude`
binary that exists is not the same as one that can answer — see [Linking Claude
Code](#linking-claude-code).

### 2. Pair

```bash
mars pair
```

This starts the bridge, opens the tunnel, and prints a QR. Scan it with your phone's camera.

**One scan covers the whole machine.** Every session on that host appears in your fleet list and
you switch between them without re-scanning. If you add a session later it shows up under *also on
this host* — tap it to enter.

If a bridge is already running and you just want the link again:

```bash
mars pair --link
```

### 3. Install it to your home screen

Rover is a PWA. Installing it means full-screen, no browser chrome, and your paired sessions
remembered. The fleet page offers a one-tap install where the browser allows it; on iOS use
**Share → Add to Home Screen**, which is the only route Safari provides.

### 4. Turn on alerts

In Rover's menu, turn on **Alerts**, then **Send a test alert** and lock the phone. From then on
your machine alerts the phone when an agent needs you, with Rover closed. On an iPhone, Rover has
to be on the Home Screen first; Android works from Chrome too.

- An agent's own question (a permission menu, a choice) alerts after a minute, once. An agent that
  has only gone quiet alerts after ten. Both are rationed; the `push_*` settings in
  `~/.config/mars/tuning.json` change that.
- A phone with Rover on its screen is not alerted. Your other phones are.
- The machine sends the alert itself, through Apple's or Google's push service, encrypted so that
  they cannot read it. It does not use the tunnel, so an alert can arrive while the tunnel is down.
- A machine that is asleep sends nothing. Sessions started by an older Mars cannot raise an alert
  until `mars reboot`; Rover says how many there are.

---

## Linking Claude Code

Two different agents use Claude Code, with deliberately different powers. Understanding which is
which is most of understanding Rover's safety model.

| | Rover chat | Manager agent |
|---|---|---|
| **You talk to it** | yes, from the phone | no — it works while you're away |
| **Reads** | the repo, panes, memos | pane output, memos, session files |
| **Can change anything alone** | **no** — `Read,Grep,Glob` only | writes files under `~/.mars` |
| **Effects reach the machine** | only when you press a card | its own notes and briefings |

### Getting `claude` working for Mars

Mars runs `claude` as a subprocess. Two requirements:

1. **Claude Code installed and logged in.** `claude --version` should answer, and a plain
   `claude -p "ok"` should return something.
2. **No stale `ANTHROPIC_API_KEY` in the environment.**

The second one bites people, so it is worth being explicit. **A key in the environment takes
precedence over your claude.ai login.** If that key is empty, expired, or has no credit, `claude`
fails outright — while your subscription is perfectly fine. The symptom is a manager that never
writes anything and a chat that returns errors, with no obvious cause.

Mars handles this rather than leaving you to discover it: every Claude Code invocation scrubs
`ANTHROPIC_API_KEY` and `ANTHROPIC_AUTH_TOKEN` first, so the subscription is used. `mars pair
--check` confirms the result and says `on your subscription (API key ignored)` when a key was
present and bypassed.

If you *want* to use an API key instead, unset it from Mars's view is the wrong lever — set it in
`~/.mars/manager/run.sh`, which is yours to edit (see below).

### Turning the manager on

```bash
mars setup --manager on                 # on (needs Claude Code; `mars setup` offers it)
mars setup --manager off                # off
```

That writes and removes `~/.mars/manager/agent.enabled`, which you can also touch by hand.

Or flip **Manager agent** in the phone's side menu, which writes the same file.

Run one turn immediately, without waiting for the daemon's clock:

```bash
mars manager
```

### How the manager is invoked, and changing it

Everything about *how* the agent runs lives in `~/.mars/manager/run.sh` — model, effort, permission
mode, which directories are in scope. Mars only decides *when* there is work. Edit that file with
an editor instead of rebuilding.

Two things about it are load-bearing:

**It runs `--permission-mode acceptEdits`.** File edits flow with nobody at the keyboard, which is
the entire point of a background agent; anything that is not an edit still gates, and a gate with
nobody watching means it does not happen. `auto` would additionally permit classifier-gated shell,
which is a wider surface than an agent reading untrusted terminal output should have.

**It denies the agent its own instructions.** `AGENTS.md`, `prompt.md`, `policy.md`, `run.sh`,
`docs/**` and `.claude/**` are refused. The agent reads terminal output, and text on a screen that
can rewrite the standing orders would turn one bad tick into a permanent condition.

If you edit `run.sh`, Mars will refuse to run the agent until you bless the change — it compares
the file to its built-in copy, and an unrecognised version stops the tick with the exact command to
approve it. Same for the instruction docs. This is not paranoia about you; it is that the file is
inside an agent's reach, and an edit to it is arbitrary shell on the next tick.

### Choosing a model for the chat

```bash
export MARS_ROVER_MODEL=claude-sonnet-5    # default
export MARS_ROVER_EFFORT=medium            # default
```

Effort is the lever worth reaching for, not model tier — capping effort on a good model beats
swapping in a lesser one, and costs nothing in judgement. Measured to first token on one machine:
sonnet-5 at low 2.6s, at medium 3.6s, haiku-4.5 3–7s with a weaker answer.

---

## Two shells

One address serves both. `mars pair` cannot know what you will open its link on, so the link does
not try to guess — the page decides when it loads.

The rule is **pointer first, width only as a tie-break**. The question is not "how wide is this"
but "what is driving it": the air gap disappears, the ergonomics invert, attention goes from
interstitial to ambient, and typing goes from expensive to free. A breakpoint cannot express any
of that.

| What you open it on | What you get |
|---|---|
| Coarse pointer, screen under 900px | **Phone** — the sliding column |
| Any fine pointer (mouse, trackpad) | **Desk** — three panes, at any width |
| Tablet — coarse pointer, lots of room | **Desk** |

`/desk` and `/rover` force one by name, and the choice is remembered: somebody who opens `/desk` on
a phone meant it, and should not be bounced back on the next visit by a rule that thinks it knows
better. `mars pair --desk` prints a link aimed straight at the desk; `mars pair --open` opens one
here, already paired.

### The desk

Three panes that do not move, because all three questions are live at once and there is room to
answer them:

- **Left — the rail.** Every paired session on the machine, always visible, always just a list.
  Selecting a row changes the centre. It never writes anything.
- **Centre — one workspace, and the record.** Either the live terminal you type in or the timeline
  of what the agent did in it. These are two views of the same workspace, not two places.
- **Right — Rover.** The chat, narrating. It is deliberately *not* the transcript: the record is
  already in the centre, and putting the timeline here with Rover behind a button makes two visual
  grammars fight over one job while hiding the thing you actually talk to.

The phone's `fleet → mission → workspace` depth is a space constraint wearing the clothes of a
conceptual one. On a screen all three are simply visible, which is the strongest version of that
design rather than a stretched one.

Nothing in the desk re-implements a surface. The timeline, the brief strip, the file explorer and
the chat are the phone's own components in a different frame — a second desktop copy of any of them
would be a second copy that drifts.

**Tap any crumb** to see everywhere it can take you — up a level, or sideways to another session
or workspace — then **hold a row to go**. The trail obeys the same rule as everything else: a tap
reads, a hold commits. Switching session or workspace is one gesture rather than climbing to the
parent and diving back down another branch.

**The conversation names itself.** Above the timeline, the desk says which conversation it is
showing and which project that conversation belongs to. When the transcript's own directory
disagrees with the workspace's, it says so in accent colour — nothing between a pane and a
transcript verifies that the conversation belongs to the pane holding it, so the line is there to
be read. Pressing it re-opens the picker.

---

## Using Rover

Everything from here describes the **phone** shell unless it says otherwise. The desk shows the
same surfaces in the frame described above, so the behaviour of the board, the panes, chat and the
manager is identical — only the navigation differs.

### Three levels

**Fleet** → the machines and sessions you have paired. **Mission control** → one session's briefing
and board. **Dive** → a single pane, live.

Inside a pane, **Terminal renderer** in the side menu switches between the DOM renderer (the
default: a parsed ANSI snapshot, roughly 60 times a second) and xterm.js (a byte stream, the same
engine a desktop terminal uses). They are two ways of drawing the same pane and you can switch
freely; xterm is generally smoother on a full-screen TUI, and the DOM path is what documents use.
Dragging your thumb in a pane running something that repaints — Claude Code, `vim`, `less` — sends
wheel events rather than scrolling a buffer, because such an app keeps its own history and there is
no scrollback for the phone to move.

Swipe left, or hold, to go deeper. The breadcrumb at the bottom shows where you are.

**The side menu opens from the glowing bar on the left edge**, at every level including the fleet
page — tap it, or swipe in from the edge and the drawer follows your finger. What is in it depends
on where you are: the fleet page's drawer holds the things that belong to the phone (pairing,
renaming a session, themes, install), and inside a session it also holds that session's own
controls — a new terminal, files, the manager, the work server.

### The gesture grammar

This is consistent everywhere, and worth learning once:

- **Tap** — reads something, or does something reversible.
- **Hold** — commits. The control fills as it charges, so you can see it happening and abandon it
  by lifting off. Entering a session, running a command, rebooting.
- **Red hold** — destructive, and it names what it will end before you finish the gesture.
  Unlinking a session, closing one.

A stray tap in a pocket cannot start, stop, or destroy anything.

### Mission control

The **briefing** is the same situation report `mars attach` gives you, in the mission-control voice:
what broke, what finished, what is still running.

The **board** lists every workstream with a verdict and a plain-English "why" under anything that
failed. Tap a row to expand it; hold to dive into its pane. A workstream waiting on a `[y/N]` shows
**Y · yes** and **N · no** buttons — you can unblock a run from a bus stop.

**Memos** are things worth your attention that are not a workstream: a stuck deploy, a credential
about to expire. Each shows its full text. You can pin, dismiss (recoverable — see *Dismissed
memos* in the side menu), or **assign** it to a worker.

### Panes

A dived pane is a real terminal with real scrollback. Tug at the top to page further back.

- **Type** with the on-screen input; **Run** sends it.
- **Arrow pad** — toggle it for anything that needs arrow keys. The pad is movable: drag its glowing
  grab bar wherever your thumb is.
- **Pickable chips** — URLs and backticked commands the agent printed become tappable chips that
  **copy to the clipboard**. They never execute; selecting text on a phone terminal is miserable and
  this is the fix for that, not a shortcut for running things.

### Assigning a worker

An assign starts a fresh Claude Code worker in a new pane, with the memo as its entire brief. It
runs `acceptEdits`, so it can write code without you approving each edit.

Read the memo before you hold — it is on screen above the button, and it is the worker's whole
instruction. Rover shows a link's real destination when the link text differs from it, so a label
cannot disguise where something points.

Workers are refused edits to files that **execute without being run**: `build.rs`, `Makefile`,
`package.json`, `Cargo.toml`, `.github/workflows/**`, `.git/hooks/**`, `.envrc`, `.claude/**`.
Those fire on your next build, push, or commit — long after the pane is closed.

---

## Rover chat

Ask about the machine in plain language: *"why did the build fail?"*

It is a real Claude Code session, so it reads the repo and the panes and answers with what is
actually true rather than a fluent guess. It keeps its thread, so follow-ups work.

It can also **offer** to act. An offer arrives as a card you press:

| Verb | What it does | Gesture |
|---|---|---|
| **open** | opens a file — checked to exist before the card is shown | tap |
| **note** | saves a memo | tap |
| **workspace** | opens a new workspace, named if it proposed a name | tap |
| **rename** | renames the workspace you are looking at | tap |
| **run** | runs a command in a pane you can watch | **hold** |
| **close** | ends this session | **red hold** |

The agent cannot execute any of these itself. It proposes; the parser enforces the shape and caps
the count at three; you press. A `run` card prints the command verbatim — read it before holding,
the same way you would read a stranger's shell one-liner before pasting it.

Two of these never choose their own target. `run` and `rename` carry no pane: the workspace you
have open decides, and your screen names it before you press. The agent is reading terminal output,
which any program on the machine can write into, so aim is the one thing kept out of its hands.

Session lifecycle — creating and renaming a *session* — is deliberately **not** in the agent's
vocabulary. Both live in the side menu, where they are your decision: **New session** inside a
session (you are already talking to the machine that would host it), and **Rename a session** on
the fleet page. Renaming a *workspace* is different and the agent may offer it: it is reversible,
it stops nothing that is running, and the agent is the thing that knows what the workspace has
been doing all morning.

---

## Naming workspaces

`terminal 3` tells you nothing from a phone. Three things can fix that, and none of them act alone.

- **The side menu** has a rename row for the workspace you are standing in, below the one for the
  session. It appears only inside a workspace — from the fleet screen there is no single workspace
  it could honestly mean.
- **Rover chat** can offer a name, as the `rename` card above.
- **The manager**, after each run, suggests a name for any workspace whose current one says nothing
  about the work. It appears on that workspace's own pane, next to the manager's other proposals,
  as one press.

**A suggestion you have dealt with does not come back.** Taking it and waving it away are the same
act — both record the decision against the workspace, which is why renaming by hand afterwards does
not resurrect the offer. The manager only speaks again when it has a *different* name to propose,
and that is the whole definition of "the work has diverged": nothing measures divergence, a
different name simply is it. A suggestion that matches what the workspace is already called never
becomes a card at all.

The manager is told to write the suggestion fresh every run and not to track what it said before,
because the suppression works by comparing names and needs no cooperation from it. Repeating itself
is free; a manager second-guessing whether it is allowed to speak is what would lose a rename that
mattered.

---

## The manager agent

While you are away it reads what the panes did, writes the mission briefing and any memos, and
scores its own runs.

- **Manager telemetry** in the side menu shows the run tally and where the time went — `ramp` is
  process start and reading, `write` is producing the documents, `wrap` is filing. A slow run
  becomes diagnosable rather than merely slow. It also names which session's daemon is hosting the
  agent right now.
- **Manager archive** keeps what it wrote, by day.
- One manager serves every session, but each phone sees only **its own session's** memos and
  briefings.

---

## Keeping the same link

By default ngrok mints a fresh random URL on every restart, so every phone has to re-scan. This is
the single most common way Rover "stops working".

Reserve a free static domain at <https://dashboard.ngrok.com/domains>, then:

```bash
mars pair --domain your-name.ngrok-free.dev
```

It is stored in `~/.mars/config.json`, so a new shell and a supervised bridge both see it. After
this the QR survives restarts and reboots.

## How your phone reaches a machine

A phone needs a public, secure address for each machine. There are two ways to get one, and a
machine uses whichever you set up. Rover does not care which: a pairing link carries the address,
and machines reached either way sit side by side in the app.

| | ngrok | Tailscale |
|---|---|---|
| Address | one per account, shared by your machines | one per machine |
| Machines at once | 3 on the free plan | no limit of three |
| To install | ngrok, on each machine | Tailscale, on each machine |
| On the phone | nothing | nothing |
| Chosen with | the default | `mars pair --via tailscale` |

`mars pair --check` says which is in use on a machine and what is missing.

### ngrok: up to three machines on one account

```bash
brew install ngrok                       # or https://ngrok.com/download
ngrok config add-authtoken <token>       # free, from dashboard.ngrok.com
mars pair
```

Do the same on a second and a third machine with the same authtoken. A free ngrok account has one
address, and your machines share it: the first bridge to start holds the address, the others stand
behind it, and each pairing link names its machine in the path
(`wss://<name>.ngrok-free.dev/m/<machine id>/ws`). `mars pair` says which of the two a machine is:

```
shared ngrok address — this machine holds it; up to three machines on this ngrok account can be paired at once
shared ngrok address — another machine on this ngrok account holds it, and this one is reached through it (three machines at most)
```

What to expect:

- **Three is ngrok's limit.** A free account (and the first paid plan) may have three endpoints
  online, and each machine uses one. A fourth is refused with `ERR_NGROK_18021`; give it an
  account of its own with `mars pair --own-ngrok`, or move to Tailscale.
- **If the machine holding the address is shut,** the others are unreachable for a short while,
  until one of them takes the address over (they try every 20 seconds). Paired phones reconnect by
  themselves.
- **Every machine must run a Mars that shares.** A machine behind an older Mars is told so at
  start: *the machine that holds this address runs a Mars from before machines could share one*.
  Upgrade that machine and restart its bridge.
- **One monthly allowance.** ngrok counts requests and data per account, so three machines share
  it.
- **Links from before this change** have no machine in the path. They keep working for whichever
  machine holds the address; re-scan a machine that is behind.

### Tailscale: an address for every machine

```bash
# install from https://tailscale.com/download, then on each machine:
tailscale up                             # sign in
mars pair --via tailscale
```

Mars asks Tailscale for the machine's name (`<machine>.<tailnet>.ts.net`), has it publish the
bridge's port with Funnel, and prints the usual link on that name. The choice is remembered in
`~/.mars/config.json`; `mars pair --via ngrok` goes back.

What to expect:

- **The first time, Tailscale needs your approval** for HTTPS certificates and Funnel on your
  tailnet. `mars pair` prints the link Tailscale gives for it; approve, then run `mars pair` again.
  A new name can take up to ten minutes to answer publicly.
- **On Linux,** let your user manage what Tailscale publishes, once:
  `sudo tailscale set --operator=$USER`.
- **On a Mac,** the Tailscale app does not put `tailscale` on PATH. Mars looks inside the app for
  it. Tailscale's own pages disagree on which Mac build supports Funnel; if `mars pair` reports
  that Tailscale would not publish the bridge, install the command-line build
  (`brew install tailscale`).
- **The machine's name becomes public.** Certificates are listed in public logs, so the address can
  be found. The pairing token is still what lets anyone in.
- **If 443 is already used** by something you publish with Tailscale, Mars uses 8443 or 10000
  rather than replace it, and the link carries that port.
- Funnel is still labelled beta by Tailscale and has bandwidth limits it does not publish.

This path is written against Tailscale's documented command output and checked with a stand-in for
the command. It has not yet been run against a live tailnet.

## A host that already runs ngrok

Mars never uses a tunnel that does not forward to its own bridge port. If another agent is
already up (a systemd service fronting some other app, say), `mars pair --check` names it and
what it forwards to. What happens next depends on whether the account has a hostname to spare.

**The account has one to spare** (a paid plan's random URLs, or a second reserved domain given
to `--domain`). `mars pair` rides the agent that is already there: it adds one endpoint of its
own, `mars-8787 → 127.0.0.1:8787`, through the agent's local API. There is no second agent, no
config edit and no restart, and the agent's own endpoints are untouched.

- **It never shares a hostname.** A pinned domain the agent already serves is refused before
  anything is sent. An endpoint the agent puts on a host it already serves is removed at once.
  With endpoint pooling, ngrok would split that host's traffic between the service and the bridge.
- **It survives the other service restarting.** Runtime endpoints die with their agent. The bridge
  checks every `rover_tunnel_heal_secs` (30 by default, in `tuning.json`) and adds its endpoint
  back. If the URL changed, it prints the new link, and unpinned phones need to re-scan.
- **Stopping it cleanly removes it.** Ctrl-C, `SIGTERM` or `SIGHUP` deletes the endpoint, and only
  if the one by that name still forwards to the bridge. A bridge killed with `SIGKILL` leaves it
  behind, and the next `mars pair` adopts it.
- **Opting out.** `MARS_NGROK_ATTACH=0` makes `mars pair` start an agent of its own instead.

If the agent refuses the endpoint, `mars pair` falls back to starting its own agent and, if that
fails too, prints the agent's reason.

**The account is on the free plan and its one domain is taken.** The free plan has exactly one
domain and no random URLs, so there is no second hostname for the bridge on that account, however
many agents it may run. Two ways in:

1. **Share the domain by path.** The bridge needs one path, `/ws`. Give the existing endpoint a
   traffic policy that forwards `/ws` to an internal endpoint for the bridge, and leave everything
   else where it was. This edits that agent's config, so it costs one restart of that agent:

   ```yaml
   endpoints:
     - name: webhooks                      # the endpoint that was already there, unchanged
       url: https://your-name.ngrok-free.app
       traffic_policy:
         on_http_request:
           - expressions:
               - "req.url.path == '/ws'"
             actions:
               - type: forward-internal
                 config:
                   url: https://mars.internal
       upstream:
         url: 5000
     - name: mars
       url: https://mars.internal
       upstream:
         url: 8787
   ```

   Then `mars pair --domain your-name.ngrok-free.app`. Mars adopts an `.internal` endpoint to the
   bridge port when the same agent serves the pinned domain, and `--check` proves the route from
   outside before anything trusts it. When no bridge is running, `/ws` returns ngrok's error page
   and the other service carries on.
2. **Give Rover a free account of its own.** This is what `mars pair` offers by itself. It
   recognises the case from the other agent's domain without sending that agent anything, and in a
   terminal it asks for a second account's authtoken:

   ```
   Rover needs a tunnel of its own, and this machine's ngrok account cannot give it one:
   this ngrok account is on the free plan, whose one domain (…) already carries the agent at …

   Give Rover its own free ngrok account — two minutes, once:
     1. sign up with a different email   https://dashboard.ngrok.com/signup
     2. copy that account's authtoken    https://dashboard.ngrok.com/get-started/your-authtoken
     3. paste it below (it is not shown; Esc cancels)
   ```

   The sign-up is the only manual step. Mars then:
   - refuses the token the machine's default ngrok config already has;
   - writes `~/.config/mars/ngrok.yml`, mode `0600`, with the token and an agent API port from
     `4041`–`4044`, leaving the machine's default config to the other service;
   - starts Rover's agent with it, failing in about a second with ngrok's own reason if the token
     is wrong;
   - pins the domain the account was given, so the QR survives restarts;
   - records the config in `~/.mars/config.json`, so every later start uses it with no setup.

   A config that has not worked yet never replaces one that has. Where no one can answer a prompt,
   such as a supervised bridge, `mars pair` says to run `mars pair --own-ngrok` once in a terminal.
   That flag also replaces the account later. Piped input is read as the token, so
   `mars pair --own-ngrok < token-file` scripts it without the token reaching argv or history.

For a URL that never changes on an account with a domain to spare, give the agent a permanent
endpoint for the bridge port in its config and Mars adopts it on the next `mars pair`, adding
nothing:

```yaml
endpoints:
  - name: mars
    url: https://your-name.ngrok-free.dev
    upstream:
      url: 8787
```

Mars will not stop, restart or edit the config of an agent it did not start. The one endpoint it
adds is its own and goes when the bridge goes. If `--check` ever tells you to stop or restart
that agent, that is a bug.

To keep the bridge running across crashes and logouts:

```bash
mars pair --supervise
```

---

## Security

**Treat the QR like an SSH private key.**

A phone that can type into your terminal can run anything you can run. The pairing token is
therefore a credential for code execution as you, and it does not expire on its own. If a QR is
photographed over your shoulder, screenshotted into a chat, or mailed to yourself, that is the whole
key.

```bash
mars serve --reset     # rotate the token, drop every paired phone
```

Keep the bridge up only while you're using it. The token is 128 bits from `/dev/urandom`, compared
in constant time and stored `0600`, so guessing is not a realistic attack — losing it is.

[`SECURITY.md`](./SECURITY.md) sets out the full boundary, including how text an agent reads is
treated as untrusted input.

---

## Troubleshooting

**"connection not established" where a spinner used to be.** The socket is not live. Rover now says
so instead of animating a promise it cannot keep. Usually the bridge is down (`mars pair --check`)
or the tunnel URL changed (see [Keeping the same link](#keeping-the-same-link)).

**The phone shows a session name I don't recognise, or one that isn't in `mars ls`.** Older builds
reported a session's *birth* name — the id of its directory — which stops being its name after a
rename. Update and re-pair; the link now carries the live name.

**The manager never writes anything.** Check `mars pair --check`. The usual cause is an
`ANTHROPIC_API_KEY` in the environment with no credit, which takes precedence over your
subscription. The second most common cause is that the agent is simply off (`agent · off`).

**"refusing to run the agent — run.sh differs from the built-in".** Something edited the runner. If
it was you, the message prints the exact command to bless it. If it was not you, delete the file and
it re-materialises clean.

**A rebooted session came back as a bare shell.** Expected when Mars could not identify which
conversation that pane held. It restores the ones it can name exactly, allows one directory-based
guess per directory, and leaves the rest empty rather than resuming somebody else's conversation
under your prompt. `mars reboot` prints this breakdown before it acts.

**Memos stopped appearing.** Memo filenames must be plain (`[A-Za-z0-9._-]`). A file named anything
else is not loaded — deliberately, because a memo's name reaches a shell when you assign it.

**The phone cannot connect and the laptop looks fine from the desk.** This is the failure Rover
exists for and the one most likely to lie to you. ngrok's local API reports the *agent's* belief,
so a tunnel whose edge session has died still lists a healthy `https://` URL, and every check you
can run at the keyboard says everything is well while the phone gets an SSL error.

`mars pair --check` and `mars pair --link` now ask the question from outside: they fetch the public
URL and require this bridge's own header in the answer, because ngrok's "tunnel not found" page is
a perfectly good HTTP response and would otherwise read as success. A failure prints what to do —
stop the bridge and the ngrok agent Mars started, then `mars pair` again.

Read the result asymmetrically. A reply has been to ngrok's edge and back, so it proves the path; a
silence could equally be *this* laptop's network, which is why nothing refuses to work on the
strength of one failed probe. If you have just upgraded, a bridge older than this check answers
without the header and is reported as such — restart it and the warning goes.

**A phone shows another workspace's summary after a reboot.** Fixed in 0.7.0, and worth knowing why
if you see it on an older build. Per-workspace files used to be named after the pane's runtime
handle — a counter that restarts at zero in each daemon — so a reboot that dropped a middle
workspace shifted every file onto its neighbour. Workspaces now carry a durable id
(`<unix-secs>-<token>-<directory>`) minted when the shell is spawned and carried across the reboot
in `restore.json`. The token matters: workspaces are born in batches, so a reboot can restore two
into the same directory in the same second, and a clock alone is not an identity. A session rebooted from a manifest written before ids existed starts its history
fresh, once.

---

## Reference

### Commands

```bash
mars pair                      # QR + bridge + link
mars pair --desk               # the same link, aimed at the desk
mars pair --open               # open it here, already paired
mars pair --all                # offer the machine, not one session
mars pair --check              # preflight, with fixes
mars pair --link               # reprint the link
mars pair --own-ngrok          # give Rover an ngrok account of its own
mars pair --via tailscale      # reach this machine through Tailscale (or: --via ngrok)
mars pair --domain <d>         # pin the tunnel URL
mars qr [--all]                # just the code, for a camera
mars pair --supervise          # hand the bridge to launchd
mars serve --reset             # rotate the token
mars manager                   # run one manager turn now
mars snapshot                  # board + briefing, no model
mars reboot [name]             # restart onto the installed binary
```

### Files

| Path | What |
|---|---|
| `~/.mars/serve.token` | the pairing token (`0600`) |
| `~/.mars/push.json` | phones that want alerts: each one's push address and signing key (`0600`) |
| `~/.mars/config.json` | `ngrok_domain`, `ngrok_config`, and other host config |
| `~/.config/mars/ngrok.yml` | Rover's own ngrok account, written by `mars pair --own-ngrok` (`0600`) |
| `~/.mars/manager/run.sh` | how the manager agent is invoked — yours to edit |
| `~/.mars/manager/agent.enabled` | the manager's off switch |
| `~/.mars/manager/memory/` | what the manager has learned |
| `~/.mars/sessions/<id>/` | per-session artifacts: memos, briefing, restore manifest |

### Environment

| Variable | Effect |
|---|---|
| `MARS_NGROK_DOMAIN` | overrides the configured stable domain |
| `MARS_NGROK_API` | the ngrok agent API to read tunnels from (default: `http://127.0.0.1:4040`, then 4041–4044) |
| `MARS_NGROK_CONFIG` | an ngrok config file of Mars's own, passed as `--config` to the agent it starts; overrides the one `--own-ngrok` recorded |
| `NGROK_AUTHTOKEN` | read by ngrok itself — a second account for the bridge without touching the default config |
| `MARS_NGROK_ATTACH` | `0` stops the bridge adding its endpoint to another ngrok agent; it starts its own instead |
| `MARS_REACH` | `ngrok` or `tailscale` for one run, over what `mars pair --via` remembered |
| `MARS_ROVER_MODEL` | model for Rover chat (default `claude-sonnet-5`) |
| `MARS_ROVER_EFFORT` | effort for Rover chat (default `medium`) |
| `MARS_BRIDGE_PORT` | port the bridge listens on (default `8787`; values ≤1024 ignored) |
| `MARS_BRIDGE_LOOPBACK` | if set, bind `127.0.0.1` only |
| `MARS_PAIR_ALL` | if set, `mars pair` offers the whole machine by default |
| `MARS_WEB_DIR` | serve the app from a local build — **development only**, see below |

### The LAN route is a development path

**Use the tunnel. `mars pair` prints a link that works from anywhere and needs nothing set up.**
Everything above describes it.

There is a second route — the browser loading Rover directly from your machine over the LAN — and
it is deliberately not a product surface. The reason is a browser rule rather than a missing
feature: a LAN link is a *page* URL, the hosted app is HTTPS, and a page served over HTTPS may not
open `ws://192.168.x.x`. So the only copy of the app that can talk to your bridge over the LAN is
one your bridge serves itself, which means having built the client locally.

If you have:

```bash
MARS_WEB_DIR=/path/to/rover/.output/public mars pair   # the LAN door now appears
mars qr                                                # a LAN QR, which never leaves your network
```

If you have not, the LAN door is not mentioned and `mars qr` points you at `mars pair`. This is on
purpose: a door that is named and then withdrawn is worse than one that was never named, and the
placeholder page a bundle-less bridge returns is a 200 that is not Rover — the most convincing kind
of broken.
