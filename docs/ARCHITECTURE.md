# bungkus-mc — Architecture

Status: proposal (product-owner decisions of 2026-09-30 applied; **Rust**
per the M0 spike, PROPOSAL.md §6). Decisions are for stage 1 unless
marked "later". Claude Code / Codex facts were checked on 2026-09-30
against Claude Code 2.1.285 and Codex CLI 0.153.4; Pi facts were checked
on 2026-10-23 against Pi 1.4.0, its official docs and extension types.
Other evidence comes from live experiments in the review scratchpad
(`sub/`, `cx/`, `merge/`, `sl/`, `dd/`) and the two M0 prototypes in
`spikes/`. "VERIFIED" means an official contract or a live check.
ASSUMPTION / UNCONFIRMED items are re-verified at implementation.

## 1. One-paragraph summary

bungkus-mc is a single Rust binary: a ratatui/crossterm full-screen app
with one event loop that owns all state. It spawns `claude`, `codex` or
`pi` as a child process in a PTY it owns and renders that PTY through an
embedded VT emulator (`alacritty_terminal`) in the right pane; focusing
that pane is interacting with the agent. It learns *structure* (session
state, subagents when exposed, current tool, waiting-for-input) and
*usage* (tokens, cost, context %, plan limits when exposed) without
parsing the screen: Claude and Codex use hooks, Claude uses its status
line, and Pi loads mc's per-launch extension. `bungkus-mc hook`,
`bungkus-mc statusline` and `bungkus-mc pi-hook` forward bounded,
trimmed JSON over a per-process unix socket. mc never parses agent
transcripts — with **one documented, contained exception**: Codex usage
comes from `token_count` records in the rollout file its hook names
(§6.3). Optionally (off by default) mc asks TypeSafe's Jev which model
tier a start prompt needs (§13). On quit it stops the agents and the
processes they left behind (§3.3).

## 2. How mc sees subagents — options evaluated

| # | Option | Gives | Costs / breaks | Verdict |
|---|--------|-------|----------------|---------|
| 1 | **PTY + embedded VT emulator** (`portable-pty` + `alacritty_terminal`) | The agent's real UI, permission prompts, colours, interactive input. Works for any CLI agent. Spike-verified against a tmux reference on every case (slash menu, shift+enter, paste, resize, Codex, CJK/emoji, alt screen, queries). | Zero structure. Our own key encoder (the crate has none). | **Use — live pane.** |
| 2 | **Tail transcripts** (`~/.claude/projects/<slug>/<sid>.jsonl` + `<sid>/subagents/agent-<id>.jsonl`; `~/.codex/sessions/…/rollout-*.jsonl`) | Full history, sessions mc did not start. | Both formats are explicitly internal (Claude docs: "changes between versions … can break on any release"; Codex undocumented and mid-migration to SQLite). Transcripts hold every secret the agent saw. | **Not for structure.** One owner-approved exception: Codex `token_count` records for usage only (§6.3). |
| 3 | **Hooks/extensions → unix socket** (Claude `--settings`; Codex `-c hooks.*`; Pi `--extension`) | Documented, structured, push-based; one normalized event shape in mc. | Only sessions mc launched (outside sessions are listed read-only, §3.4). Codex needs one-time hook trust. One bridge process per event. Pi exposes no subagent events. | **Use — structure.** |
| 4 | **Headless structured mode** (`claude -p --output-format stream-json`, `codex exec --json`, Codex app-server JSON-RPC) | Cleanest structured stream incl. usage. | Not the agent's interactive UI: mc would have to build chat + permission UIs — a different product. | **Not for stage 1.** |
| 5 | **tmux/zellij panes** | Detach for free. | Two code paths, requires a multiplexer, mc cannot draw inside another pane. | **No.** Run mc *inside* tmux instead. |

Recommendation: **1 + 3** (plus Claude's status line, Codex's usage reader
and Pi's numeric extension reports for usage, §6).

## 3. Process model

```
 terminal (kitty / ghostty / tmux ...)
   │ raw mode, alt screen (crossterm)
   ▼
 ┌──────────────────────────────── bungkus-mc (one process) ─────────────────────────────┐
 │  UI thread: the event loop owns the whole model (Elm-style)                              │
 │   ├─ projects pane   ├─ sessions pane (selected project)   ├─ output pane               │
 │                                                             (one alacritty Term/session) │
 │  threads → one mpsc channel of AppEvent into the loop:                                   │
 │   • pty reader ×N   → PtyOutput{sess, bytes}   on a BOUNDED SyncSender (64 × 32 KiB)     │
 │   • pty writer ×N   ← Vec<u8> on an unbounded Sender: keys, paste, query replies (§4.1) │
 │   • child waiter ×N → ChildExited{sess, code}  (reader EOF, or 500 ms after wait, §4.1)  │
 │   • socket listener → Hook / Usage                                                       │
 │   • codex usage tail ×N → Usage (§6.3)                                                    │
 │   • proc scan       → Descendants (§3.3, 2 s; 10 s while all are quiet)                   │
 │   • update check    → UpdateAvailable (once an hour)                                     │
 │   • route request   → Routed (§13, only for a routed `n` start)                          │
 │   • input reader    → Input (keys, mouse, paste, resize, focus) via ratatui::crossterm   │
 │  the loop: recv_timeout(deadline) → drain with try_recv → update model → one render     │
 │            deadline = min(next animation tick, each Term's sync_timeout())               │
 │                                                                                          │
 │  unix socket  $BUNGKUS_MC_SOCK = clean(${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}})/bungkus-mc-<uid>/<pid>.sock │
 └───────────┬──────────────────────────────────────────┬───────────────────────────────────┘
             │ PTY; env += BUNGKUS_MC_SOCK,             │ PTY; same env
             │        BUNGKUS_MC_SESSION=<mc id>        │
             ▼                                            ▼
   claude --session-id <uuid> --settings '{…}' [--model m] [--name n] -- <prompt>    codex -c 'hooks.PreToolUse=[…]' [-m m] … -- <prompt>
             │ runs hooks + statusLine via `sh -c`          │ runs hooks via `sh -c`; writes rollout-*.jsonl
             ▼                                              ▼
   bungkus-mc hook | bungkus-mc statusline ──one JSON line──▶ socket ──▶ listener thread
   (exit 0 always; never blocks the agent beyond its own runtime)
```

Pi is the third launch path: `pi --extension <private mc file>
--session-id <uuid> [--model m] [--name n] -- <prompt>`. The bundled
extension calls mc's canonical executable as fixed argv `pi-hook` (never a
shell), forwarding lifecycle metadata and numeric usage over the same
socket. Without a socket or extension file, Pi's PTY remains fully usable
and its card degrades to output-only.

- One process, no daemon, no async runtime. Socket per pid so two mc
  instances never cross-talk. If the socket directory cannot be created or
  verified (§7, SECURITY.md), or the path exceeds the 104-byte `sun_path`
  limit, mc runs **without a socket**: every card is "output only" with
  the hint from DESIGN.md §11. The live pane never depends on the socket.
- Agents are ordinary children; `portable-pty` makes the child the session
  leader of its PTY (inside the crate, not in our code), so the process
  group is the child's pid.
- Prompt: `n` optionally takes an initial prompt, passed as one positional
  argument after `--` (verified against all three CLIs). It becomes the
  card title fallback (§5.3).

### 3.1 Child environment (decided)

Start from `std::env::vars_os()` and then:

- set `TERM=xterm-256color`, `COLORTERM=truecolor` — the child talks to
  *our* emulator, a 256-colour+truecolor xterm-class VT, not to the host;
- unset the host-terminal identity vars `TERM_PROGRAM`,
  `TERM_PROGRAM_VERSION`, `KITTY_WINDOW_ID`, `TMUX`, `TMUX_PANE`,
  `WEZTERM_*`, `ITERM_*` (agents probe these to pick notification and
  hyperlink strategies);
- unset `TYPESAFE_API_KEY` (the routing key is mc's, never the agent's);
- **unset the agents' session-marker variables** (spike finding: a child
  inherited `CLAUDE_CODE_CHILD_SESSION` and stopped saving its transcript).
  Claude's denylist is `CLAUDECODE`, `CLAUDE_CODE_CHILD_SESSION`,
  `CLAUDE_CODE_ENTRYPOINT`, `CLAUDE_CODE_EXECPATH`,
  `CLAUDE_CODE_MESSAGING_SOCKET`, `CLAUDE_CODE_MESSAGING_TOKEN`,
  `CLAUDE_CODE_SESSION_ATTENDED`, `CLAUDE_CODE_SESSION_ID`,
  `CLAUDE_EFFORT`, `CLAUDE_PID`. Pi's is `AI_AGENT`,
  `PI_CODING_AGENT`, `PI_SESSION_ID`, `PI_SESSION_FILE`, `PI_PROVIDER`,
  `PI_MODEL`, `PI_REASONING_LEVEL`. No Codex marker was found. **User
  configuration vars are kept**: `CLAUDE_CONFIG_DIR`,
  `CLAUDE_CODE_PROJECT_DIR_NAME`, deliberate `CLAUDE_CODE_*` settings,
  `CODEX_HOME`, `PI_CODING_AGENT_DIR`. This is an explicit denylist, not
  a prefix wildcard; a test asserts denied and kept names;
- add `BUNGKUS_MC_SOCK`, `BUNGKUS_MC_SESSION`; Claude also gets
  `BUNGKUS_MC_USER_STATUSLINE` (§6.2), and a hooked Pi gets
  `BUNGKUS_MC_EXE`, the canonical executable used for fixed-argv
  `pi-hook` calls;
- set `GH_CONFIG_DIR` when the global `ghConfigDirs` has an entry for the
  workspace the child runs in (the longest workspace folder that contains
  the child's folder; both sides may start with `~`). mc is one process
  for every workspace, so without this `gh` acts as one account in all of
  them. The terminal pane and the editor popup get it too, and so do
  mc's own `gh` reads for issue / pull request links (`app/links.rs`), so
  a card's links come from the account its session uses. mc only names
  the folder: it does not read it or handle a token.

The emulator's default foreground/background are **the theme's painted
`bg`/`fg`** (`#1c2a21`/`#d6e2d3` dark, `#f0f3d8`/`#1f2a22` light) whenever
mc paints (TrueColor and `background: "paint"`), so the agent's screen
blends into the pane; otherwise the host's colours (queried once at start:
mc writes `OSC 10 ; ? ST` / `OSC 11 ; ? ST` to the tty and waits for the
reply with `rustix::event::poll` on stdin for up to 200 ms **before**
crossterm's input reader is started — crossterm has no API for this, and a
late reply would otherwise leak into the key stream; the theme's reference
values are used when the host does not answer). **OSC 10/11 replies to the agent
carry those same colours** (spike finding: the prototype answered fixed
values; mc answers `Event::ColorRequest` from the active theme), so
agents pick their dark (or light) theme to match. On a theme switch mc
also writes a colour-scheme report (`CSI ? 997 ; 1 n` dark, `2 n` light) to
running Claude sessions, so Claude's `auto` theme follows without a restart.

### 3.2 What happens when mc quits while agents run (decided by the owner)

**Stop the agents, stop what they started, remember the session ids, offer
resume.**

- `q` with running sessions → a **fresh process-tree scan**, then the
  confirm dialog listing the sessions first, then every tracked descendant
  (§3.3) as `basename(comm) [:ports] pid <n>` — never argv — with a
  `[stop]`/`[keep]` toggle per row (`space`); after 8 rows the dialog shows
  `… and N more` (DESIGN.md §5.5). **Exactly the listed set is signalled.**
- **Default-keep rule.** Rows start as `[keep]`, and the SIGHUP path (no
  dialog) never signals them, for: any `comm` inside an app bundle under an
  `Applications` folder (`…/Applications/*.app/Contents/…`; M7: Homebrew's
  `Python.app` interpreter is not a desktop app and starts as `[stop]`);
  the agents `claude`, `codex` and `pi`;
  basenames `gpg-agent`, `ssh-agent`, `tmux`, `screen`, `watchman`,
  `ollama`, `colima`, `docker`, `code`; and anything in config
  `cleanup.keep`. Everything else starts as `[stop]`.
- Confirmed, per session: `rustix::process::kill_process_group(pgid,
  SIGTERM)`, wait ≤ 3 s, then SIGKILL to the group **only if the waiter has
  not yet reported exit**; wait for the reader to drain; then for each
  `[stop]` descendant — identity re-checked as pid **and** process start
  time (Linux: `pidfd_open` the pid, re-read `/proc/<pid>/stat`, then
  `pidfd_send_signal`, so the check and the signal cannot race; macOS:
  re-read `ps` for that pid, then `kill`) — SIGTERM, 3 s grace, SIGKILL.
  `EPERM` → the row shows `could not stop`. Signals go only to the group
  mc created or to observed descendants, never to anything merely
  because it holds a port. The socket stays open until the last child has
  exited so `SessionEnd` hooks are delivered.
- A user-initiated `x` or quit forces the session state to **`stopped`**,
  even when the agent's exit code is non-zero (test).
- `x` (stop one session) runs the same routine for that session, with the
  same dialog.
- Each session's `agentSessionId` is in `sessions.json`; `r` runs the resume
  argv (§5) in the stored `cwd`.
- A session that quit (or terminal close) stopped is stored with
  `"resume": true`; the next start resumes each one whose `cwd` is a
  project of the open workspace, with the same argv as `r`. Sessions
  stopped with `x`, wrapped or failed stay as they are, and so does a
  hooked session that never got a prompt (nothing was saved to resume).
- SIGHUP/terminal close: same as quit, without the dialog, keep rule applied.

Detach was considered and rejected for v0.1 (owner decision): Claude and
Codex have daemons (`claude --bg`/`attach`, `codex app-server`), while Pi
has durable session files; stop + resume is the stage-1 behavior.

### 3.3 Descendant tracking (dev servers and friends)

- **Observation, not guessing.** Every 2 s while any session runs (10 s
  while none of them writes output), one process-tree snapshot is taken and, for each session, the set of
  processes reachable from the agent's pid via `ppid` is added to that
  session's `descendants` set. A process seen once stays in the set even
  after it reparents to init/launchd. Entries whose `{pid, startTime}` is
  **missing from a new snapshot are pruned**. (`// ponytail:` a process
  that forks and reparents between two scans is missed; shorten the
  interval if that shows up.)
- **Identity = pid + start time.** Each entry is `{pid, start_time, uid,
  comm}`; before any signal the start time is re-read and must match.
- **Discovery, minimal per OS** (one snapshot = one exec or one `/proc` walk):
  - Linux: `/proc/<pid>/stat` for ppid, `comm` and `starttime`;
    `std::fs::metadata("/proc/<pid>")` for the owner uid; no external tools.
  - macOS: `Command::new("ps").args(["-axo", "pid=,ppid=,uid=,lstart=,comm="]).env("LC_ALL", "C")`.
    Parsing: three ints, then **exactly five** `lstart` tokens, then `comm`
    as the rest of the line (it may contain spaces). A ja_JP-locale
    fixture guards the `LC_ALL=C` requirement.
  - Entries whose uid is not ours (`rustix::process::getuid`) are dropped.
- **Ports are annotation only,** on both OSes via
  `lsof -nP -iTCP -sTCP:LISTEN -a -p <pid,pid,…>` once when the dialog
  opens; missing `lsof` = no port labels, nothing else.
- `comm` goes through `sanitise()` before display; argv is never read.
- Scope: descendants of mc-launched agents only.

### 3.4 Sessions started outside mc (read-only)

A thread lists them every 5 s (`src/external.rs`) and sends
`AppEvent::External`; the model keeps the latest list apart from its cards.

- **Claude:** `claude agents --json`, run when a `claude` process came or
  went and every 30 s otherwise (each run starts the whole runtime, about
  100 ms of CPU; the listing is kept in between) (fixed argv, stdin closed, stdout
  capped at 1 MiB, killed after 3 s). Each row gives pid, cwd, name,
  session id and `status`: `busy` → working, `idle` → your turn, a status
  about waiting/input/permission → needs you. Rows of `kind`
  `background` are left out: Claude's own daemon runs those agents
  (forks, background tasks) without a terminal, so there is nothing to
  take over.
- **Codex / Pi:** neither has an equivalent listing. A process of this
  user whose `comm` basename is `codex` or `pi`, and whose parent is not
  the same command (an npm/native wrapper), counts as one session. Codex's
  app-server daemon is excluded. Folders come from one
  `lsof -a -d cwd -p <pids> -Fpn` call; state is "running". A Node-hosted
  Pi process cannot be distinguished without argv and is omitted.
- A row whose cwd is the project folder or below it shows in that
  project, after mc's cards; one in no project folder (outside the
  workspace, or a folder since deleted) and in no other saved workspace shows under an `elsewhere` row
  that ends the projects list while there is one, with its folder; its state feeds the projects-pane spinner and
  badge. Sessions mc started are left out by pid, tracked descendant pid,
  or session id.
- `x` on one asks "Stop … (pid N)?"; `y` sends SIGTERM if a fresh
  snapshot still shows that pid as this user's
  `claude`/`codex`/`pi`/`node` (pid + start time re-checked), nothing else.
- Otherwise read-only while they run: no output, no INTERACT, never signalled,
  never written to `sessions.json`, no transcript read.
- **Quick sessions** (`src/app/quick.rs`, issue #46): a session whose
  folder is the workspace root is quick (nothing extra stored). It runs in
  a popup whose PTY is sized to the popup, not the output pane. Moving it
  stops it (SIGTERM to its group, as `x`), then launches the resume in the
  project with `replaces`, so the card is replaced: Claude `--resume <id>
  --fork-session` (verified: the session continues in the new folder with
  its conversation and is saved under that project as a new id), Codex
  `resume <id>` (same session, runs in the new folder). A new project is
  `create_dir` + `git init` (fixed argv) and a rescan.
- **Take over** (`src/app/takeover.rs`): `enter` on a Claude row (its cwd
  must be the project folder and its session id a UUID) opens a dialog
  that waits for the user to quit it in its own terminal. mc checks the
  pid every 300 ms with signal 0 (`test_kill_process`; nothing is
  delivered) and, once it is gone, launches `claude --resume <id>` in the
  project like `r` does, so it becomes an ordinary card. Codex rows are
  refused: nothing tells mc which Codex session a process is.

### 3.5 The user's tools: editor popup and terminal pane

`o` and `t` run programs of the user's, not agents (`src/app/tools.rs`):
vim (the `editor` setting, else `$VISUAL`/`$EDITOR`, when it is
`vi`/`vim`/`nvim`, or with none set the first of `nvim`/`vim`/`vi` on
`PATH`, with `.` in the project) in the popup, and `$SHELL` in the terminal pane below the output
pane, one shell per session, kept by the session's id and started in the
folder it works in (per project folder while no session is selected). mc needs no other program
for either (no tmux, no terminal app): both use its own PTY and emulator. Each is a `Session` (same PTY, emulator, threads and scrubbed
environment as an agent) held by the model next to the cards, not as one:
no card, no hooks, no usage, nothing in `sessions.json`, not in the stop
dialog. Its PTY events are told apart by id. While the terminal pane
shows (the selected session has a shell and `t` did not hide it), the output pane and every session's PTY are a third shorter. `ctrl-t` shows the same shell as a popup instead (`TermPlace::Popup`): drawn only while it has the keys, the shells' PTYs at the popup's size, the output pane at its full height. A
tool ends when its program exits, when mc does (the PTY closes, the
kernel sends SIGHUP), or, for a shell, on `T` or when its session ends (mc sends SIGHUP
to its process group and forgets it once it has exited). Any other editor is spawned once with an argument
vector, null stdio and its own process group, and left alone.

### 3.6 Issues and pull requests (`src/app/links.rs`)

mc links a session to the pull request and issue of the branch its folder
is on, through the user's own `gh` CLI (fixed argv, no shell, null stdin,
own process group; mc holds no token). Per folder: `gh pr view --json
number,title,state,url,closingIssuesReferences`, then `gh issue view <n>
--json number,title,state,url` for the number in a branch named
`i{issue#}-…`; without one the issue is the first the pull request
closes. The read
runs on a background thread, one at a time, after the 5 s repository
status: for a folder whose branch is not the one last read, and for the
folders of running sessions every 60 s in the selected project, every
10 min in the others. Results are kept per folder in the
model (not in `sessions.json`; they are read again on start) and arrive
as `AppEvent::Links`. The `i` popup asks `gh pr list` and `gh issue list`
(30 each) when it opens, and `gh issue view <url> --json body,comments` (or `gh pr
view`, with `reviews`) when `enter` asks for a row's description and comments, plus
`gh api repos/<owner>/<repo>/pulls/<n>/comments` for a pull request's review
comments on code (owner, repository and number taken from its
`https://github.com/` URL and checked; the first 100), all put in date order, which `src/app/markdown.rs` reads
(sanitised line by line; headings, lists, quotes, rules, fenced code and
inline code, bold, italic and link text; no crate), wrapped and capped at
2000 lines. The model keeps styled runs (`Ink`); `ui` gives them colours. `P`, `I` and `o` in the popup hand the URL to
the desktop's opener, the same path as `O`. Without `gh`, a login or a
GitHub remote every call fails and nothing is linked.
### 3.7 Activity overlay (resource use, display only)

`A` shows what mc uses of the device (`proc/usage.rs`, `app/activity.rs`).
Nothing is sampled unless the overlay is open; then, every 2 s on a
background thread:

- macOS: `ps -axo pid=,ppid=,rss=,cputime=` and `sysctl -n hw.memsize`,
  fixed argv, `LC_ALL=C`. Linux: `/proc/<pid>/stat` (ppid, `utime` +
  `stime`, `rss` pages; page size and clock ticks from `rustix::param`)
  and `MemTotal` of `/proc/meminfo`. Lines that do not fit are skipped.
- CPU % = the CPU time a group gained between two samples over the wall
  time between them (100 % = one core), so both OSes use one rule and the
  first sample shows `-`.
- Groups: mc's own pid; per running session the agent pid, its tracked
  `descendants` (§3.3, so reparented ones count) and everything below
  them by `ppid`; then the rest of mc's subtree (terminal-pane shells, the
  editor popup). A pid is counted once.
- Temperature: the hottest `/sys/class/thermal/thermal_zone*/temp` on
  Linux. macOS has no unprivileged source short of `IOKit` FFI
  (`unsafe`) or `sudo powermetrics`, so it shows `n/a`.
- The figures never feed tracking or stopping; argv is never read.

### 3.8 Changes popup (`src/app/diff.rs`, display only)

`D` shows the files the selected session changed in the repository its
folder is in, committed on its branch or not, and the diff of the
highlighted one. The folder is the one the session's last hook event
named in `cwd` when that is a worktree under the project's
`.claude/worktrees/` or a folder outside the project (`Card::moved`, kept
in `sessions.json`; main agent only, since a subagent may have a worktree
of its own), else the worktree mc started it in, else the project. Everything is read with
`git` (fixed argv, no shell, null stdin, own process group,
`--no-optional-locks`) on a background thread, and only while the popup
is open:

- The list: `git rev-parse --show-toplevel`, then `git status --porcelain
  -z --untracked-files=all` (`AppEvent::Changes`). A renamed entry's old
  name is skipped. After those, the files changed only in the branch's
  commits: `git diff --name-status -z --no-renames <base> HEAD`, where
  `<base>` is `git merge-base HEAD origin/HEAD` (`HEAD` when there is no
  `origin/HEAD`, which leaves the uncommitted changes only).
- A diff, when a file is highlighted: `git --literal-pathspecs diff
  --no-color --no-ext-diff <base> -- <path>` at the repository's root
  (committed, staged and unstaged changes together), or
  `git diff --no-index -- /dev/null <path>` for an untracked file
  (`AppEvent::Diff`). An answer for a file that is no longer highlighted,
  or for another repository,
  is dropped. Tabs become four spaces, every line goes through
  `sanitise()` (400 characters at most), and a diff is cut at 5000 lines.
- The path `git status` printed goes back to `git` unchanged, after `--`;
  it is sanitised only where it is drawn.
- mc never writes to the repository: no staging, discarding or commit.

## 4. Data flow

### 4.1 Live output

Per session: one `MasterPty`, one `alacritty_terminal::Term<Listener>` +
`Processor` (owned by the UI thread), one **reader thread**, one **writer
thread**, one **waiter thread**.

```
                 bounded SyncSender (64 × 32 KiB)                    unbounded Sender<Vec<u8>>
 pty master ──▶ reader thread ────────────────────────▶ UI thread ◀──────────────────────── writer thread ──▶ pty master
  (read)        PtyOutput{sess, bytes}                  │  update():                          owns the one
                EIO / EOF → ReaderClosed{sess}          │   processor.advance(&mut term, &bytes)   MasterPty::take_writer()
                                                        │   Term listener: Event::PtyWrite(reply)  drains the channel,
                                                        │     └─ writer_tx.send(reply)  (never blocks)  writes, ignores EIO
                                                        │   keys / paste / mouse (INTERACT):
                                                        │     └─ writer_tx.send(keys::encode(..))
                                                        │  render(): term.renderable_content() → ratatui cells
                                                        │     (skip WIDE_CHAR_SPACER; colours → Color::Rgb/Indexed)
 child ───────▶ waiter thread: Child::wait() ──▶ ChildExited{sess, code} (see exit rule below)
```

- **The UI thread never blocks on the PTY.** Everything that must reach the
  child — encoded keys, paste, mouse, and the emulator's own query replies
  (DSR/CPR, DA1/DA2, OSC 10/11/12 with the painted theme colours, CSI 18 t,
  kitty keyboard mode query) — is a `send` on the writer channel; the writer
  thread is the only holder of the PTY writer. The Term listener that
  alacritty calls with `Event::PtyWrite` is a struct holding that `Sender`.
  `Event::TextAreaSizeRequest` (CSI 14 t, pixel size) is not answered by
  the crate; mc answers it from the writer with the pane's cell size ×
  a nominal cell size (M3).
- **Backpressure.** The reader's channel is bounded; a flooding agent fills
  it and the reader blocks on the PTY, which slows the agent instead of
  growing memory. The loop drains everything queued with `try_recv` and
  renders **once** per wake-up.
- **Where `Term` lives — the M3 check.** The design advances `Term` on the
  UI thread. The spike measured `seq 500000` in 0.48 s (Go 5.9 s, tmux
  0.6 s) *headless, with `Term` advanced on a pump thread*, so that number
  proves the emulator, not this placement. M3 replays
  `spikes/cases/flood-seq.json` and `flood-color.json` **interactively**;
  if the UI thread cannot keep up (input latency over 100 ms during a
  flood), the fallback is the spike's model — a pump thread owning `Term`
  behind a mutex, the UI thread locking only to render. **Result (M3):**
  `seq 500000` through a session in the release build, measured from
  `enter` in the picker to the card showing `wrapped`, took 0.58 s in tmux
  at 130×40 — on par with tmux itself — so `Term` stays on the UI thread.
- **Child exit rule.** `ChildExited` is sent on reader EOF/EIO **or** 500 ms
  after `Child::wait` returns, whichever comes first: a descendant (a dev
  server) may hold the PTY slave open after the agent is gone, and the
  reader would otherwise never see EOF. The reader treats `EIO` as EOF.
  PTY writes after exit (`EIO`) are ignored (spike finding: the prototype
  exited 1 on them).
- **Synchronized updates from the agent (DEC 2026).** alacritty parks
  output while the agent is inside a BSU/ESU pair and exposes
  `Term::sync_timeout()`; the loop's `recv_timeout` deadline is
  `min(next animation tick, each Term's sync_timeout())`, and when that
  deadline fires the loop calls `stop_sync()` and marks the pane dirty, so
  a lost ESU can never freeze a pane (M3 test: BSU with no ESU renders
  after 150 ms).
- **Rendering is on a dirty flag or a tick**, not every 16 ms (spike
  finding). `PtyOutput` for the visible session, any model change and any
  resize set `dirty`; the loop renders once per wake-up when dirty, and on
  the 350 ms animation tick only while something animated is on screen.
  Each emulator records that it changed (output, or a flushed synchronized
  update), and after each batch the loop asks whether one that can be on
  screen did: the selected session, the quick popup's, the tools, or a
  card's first output (it stops warming up). Output of any other session
  renders nothing until it is selected. Renders for output are at least
  16 ms apart (`FRAME_GAP`), so busy agents streaming small reads cost at
  most about 60 frames a second; hooks, usage reports and scan results
  share that gap. Input and ticks render at once and do not move it, so a typed key's echo is not held back. A deadline
  that has passed is a tick before any queued event, so output cannot
  starve the animation.
- **Kitty keyboard toward the agent.** M3 builds the emulator with
  `Config { kitty_keyboard: true, .. }` so agents that push kitty flags see
  them advertised, and the encoder emits CSI-u while a flag is active
  (below).
- Resize: a crossterm `Resize` event (coalesced to one frame) resizes
  **every** emulator (`Term::resize`) and PTY (`MasterPty::resize`), not
  only the visible one.
- Scrollback: `Config::scrolling_history = 10_000` per session. The mouse
  wheel over the output pane calls `scroll_display(Scroll::Delta(±3))`;
  any forwarded key snaps to the bottom. On the alternate screen (Codex's
  TUI) there is no history and the hint `scroll inside the agent` appears.
  Whether to launch Codex with `--no-alt-screen` is tested in M3; default
  **off**.
- **Input in INTERACT** goes through our own encoder, `term/keys.rs`, taken
  from the spike (98 lines: printable → UTF-8; ctrl → C0; alt → ESC prefix;
  arrows/home/end in CSI or SS3 by DECCKM with xterm `;m` modifiers;
  PgUp/PgDn/Ins/Del/F1–F12; `shift+tab` → `CSI Z`; `shift+enter`/
  `alt+enter` → `ESC CR`). `alacritty_terminal` has no key encoder (it
  lives in the Alacritty binary), but it tracks DECCKM, 2004 and the kitty
  keyboard mode stack, so **kitty CSI-u output toward the agent is an M3
  task (~80 lines)** driven by those flags — and on the host side crossterm
  pushes `DISAMBIGUATE_ESCAPE_CODES` where the outer terminal supports it,
  so `shift+enter` is distinguishable from `enter` (on a legacy outer
  terminal it is not, and the agent gets CR). Paste → bracketed paste iff
  the child enabled mode 2004 (ESC stripped inside), else raw with LF → CR.
  **Mouse is forwarded** to the agent as SGR when `TermMode::MOUSE_MODE`/
  `SGR_MOUSE` is set (M3, ~30 lines; the spike did not). `ctrl-z` is
  swallowed. A table test covers the encoder both ways and asserts every
  other key — `esc`, `tab`, `shift-tab`, arrows, all ctrl chords — reaches
  the PTY.
- **Queries answered** (M3 checklist from the spike): DSR/CPR, DA1/DA2,
  OSC 10/11/12 with the painted theme colours, CSI 18 t (character-cell
  size, answered by alacritty itself via `PtyWrite`), **CSI 14 t** (pixel
  size, `TextAreaSizeRequest`, answered by mc — the spike ignored it),
  kitty keyboard mode query.

### 4.2 Rendered-output sanitiser (allowlist)

The emulator gives cells, not bytes, so the output pane cannot leak
sequences; the allowlist is the *cell-to-buffer* mapping: only printable
graphemes (wide and combining included) and SGR attributes (fg/bg/bold/
dim/italic/underline/reverse) are copied into the ratatui buffer; OSC 8
hyperlinks are dropped in stage 1; nothing else exists in a cell. The
string sanitiser applies to everything from hooks, prompts, directory
names, process names and the Codex rollout reader: strip any `ESC`-led
sequence (CSI/OSC/DCS/APC/PM/SOS to their terminator), then drop every
char < 0x20 except `\t` (one space), 0x7F, and U+0080–U+009F; truncate.
Hostile corpus (fed to the emulator and to the string sanitiser; the
emulator must neither leak nor mis-render): OSC 52, OSC 0/2, OSC 8 with
`file:`/`javascript:`, OSC 1337, OSC 9/99/777, kitty APC graphics, tmux
DCS passthrough, XTWINOPS `CSI 21 t`, DECRQSS, DA/DSR/XTVERSION echoes, C1
bytes, `ESC c`, `CSI ? 1049 h/l`.

### 4.3 Structure (hook events)

```
Claude/Codex ──sh -c '<exe> hook'──▶ bungkus-mc hook
Pi extension ──spawn(<exe>, ["pi-hook"])──▶ bungkus-mc pi-hook
   bounded stdin + BUNGKUS_MC_SOCK/SESSION; trimmed one-line JSON; exit 0
listener thread ──▶ AppEvent::Hook ──▶ Model::hook ──▶ Card::reduce(&event, now)
```

Session state machine (decided; shared by all agents):

```
 launch/SessionStart ─► your turn (nothing happening yet)
 UserPromptSubmit, PreToolUse, PostToolUse, SubagentStart ─► running        (also clears needs-you)
 Notification{permission_prompt | agent_needs_input | elicitation_dialog}   ─► needs you
 PermissionRequest (codex)                                                  ─► needs you
 Notification{idle_prompt}                                                  ─► ignored
 Stop  with no running children (per background_tasks)                      ─► your turn
 Stop  with running children                                                ─► running
 SubagentStop ─► child wrapped; last child + main already stopped           ─► your turn
 process exit 0 ─► wrapped      exit ≠ 0 ─► failed (reason = last non-empty emulator line, sanitised)
 user x / quit ─► stopped (regardless of exit code)
```

Subagents (flat list, no nesting in stage 1):

- `SubagentStart{agent_id, agent_type}` adds a child (VERIFIED fields).
- Description: the `PreToolUse` for `tool_name == "Agent"` (Claude) / a
  name ending in `spawn_agent` (Codex 0.159.2 sends
  `collaborationspawn_agent`, recorded in M6) carries
  `tool_input.description` (Claude) or `tool_input.task_name` (Codex, e.g.
  `say_hi`); the next unpaired `SubagentStart` takes it (FIFO). Codex's
  `Stop` has no `background_tasks`; its list comes from
  `SubagentStart`/`SubagentStop` alone.
- **`background_tasks` is authoritative.** Every Claude `Stop` and
  `SubagentStop` carries `background_tasks: [{id, type: "subagent",
  agent_type, description, status}]` (VERIFIED); the child list is
  reconciled to it on each.
- `SubagentStop{agent_id, agent_transcript_path, last_assistant_message}`
  marks the child wrapped.
- `PreToolUse`/`PostToolUse` carrying `agent_id` update that child's tool.

Recorded in M4 (Claude Code 2.1.285, `src/agent/testdata/claude/session.jsonl`,
scrubbed): **hooks run concurrently** (two events of one tool call can
arrive in either order, so each connection is independent); Claude runs
internal helper agents whose `SubagentStop` has an empty `agent_type` and
an unknown `agent_id` — they are ignored, since only agents seen through
`SubagentStart` or a running `background_tasks` entry are listed; a
`Notification` for a permission prompt carries `notification_type:
"permission_prompt"` and the message "Claude needs your permission";
`SessionStart` and `UserPromptSubmit` carry `session_title` (the `--name`).
On macOS the listener must not drop a connection whose peer already
closed: setting its read timeout then fails with `EINVAL`.

Session-id binding: Claude and fresh Pi sessions get mc's generated UUID
through `--session-id`. Codex binds on the first hook event. Pi resumes
accept its documented 1–64 character id alphabet (`A-Za-z0-9._-`, with
alphanumeric ends); Claude and Codex resume ids must parse as UUIDs.
After binding, the reducer ignores events whose `session_id` differs
(nested agent runs can inherit mc's env).

Claude runs hooks and the status line **only after the workspace-trust
prompt has been answered**, and managed settings with `disableAllHooks` /
`allowManagedHooksOnly` drop ours entirely: no event of any kind within
10 s → "output only" with a hint naming both causes; the card leaves
"output only" the moment any event arrives.

## 5. Agent adapter boundary

There is no adapter trait. An agent is a variant of `agent::Kind`, and
what differs between agents is a `match` arm on it. The boundary is four
pieces in three modules:

```rust
// src/agent/mod.rs — which agent, and its launch argv

pub(crate) enum Kind { Claude, Codex, Pi }       // serde: lowercase; default Claude
impl Kind {
    const ALL: [Kind; 3];                        // picker order
    const fn command(self) -> &'static str;      // "claude" | "codex" | "pi"
    const fn badge(self) -> char;                // 'C' | 'X' | 'P'
    const fn product(self) -> &'static str;
    const fn models(self) -> &'static [&'static str]; // `n` picker; "default" = no flag
}

/// What the user chose in the `n` picker.
pub(crate) struct Launch {
    id: SessionId,                // mc's id; Claude and Pi get --session-id
    model: Option<String>,
    name: Option<String>,         // --name for Claude/Pi; card-only for Codex
    prompt: Option<String>,       // one argument after `--`
    settings: Option<String>,     // Claude --settings JSON
    hook_args: Vec<String>,       // Codex -c hooks.*
    pi_extension: Option<PathBuf>,// Pi --extension; None without a socket
    resume: Option<String>,       // validated for the selected agent
    pick: bool,                   // open the agent's own past-session list
    fork: bool,                   // Claude --fork-session on resume
}

/// The one place CLI flags are written (§5.1, §5.2). No shell.
pub(crate) fn argv(kind: Kind, program: &Path, args: &[String], launch: &Launch) -> Vec<OsString>;
pub(crate) fn find_on_path(name: &str, path: &OsStr) -> Option<PathBuf>;

// src/agent/claude.rs — EVENTS, command(exe, subcommand), user_statusline(cwd, config_dir), settings(exe, user)
// src/agent/codex.rs  — EVENTS, hook_args(exe)
// src/agent/pi.rs     — bundled extension install and Pi session-id validation

// src/ipc/mod.rs — what crosses the socket

/// One hook event, trimmed; every field defaults when absent.
pub(crate) struct HookEvent {
    name: String,                     // hook_event_name, ≤ 64 chars (ids too)
    session_id: Option<String>,       // the agent's own; compared, not parsed
    agent_id: Option<String>,
    agent_type: Option<String>,
    tool_name: Option<String>,
    tool_use_id: Option<String>,
    tool_desc: Option<String>,        // tool_input.description | task_name (codex), ≤ 200 chars — the only tool_input field kept
    notify: Option<String>,           // notification_type (claude) | "permission_request" (codex)
    last_message: Option<String>,     // ≤ 200 chars
    session_title: Option<String>,    // claude, ≤ 80 chars
    background_tasks: Option<Vec<BackgroundTask>>, // ≤ 64 of {id, kind, agent_type, status, description(≤200)}; None when absent
    transcript: Option<String>,       // stored opaque; read only by the Codex usage reader
    cwd: Option<String>,              // the folder the agent works in now (§3.8)
}

/// One line on the socket.
pub(crate) struct Wire { mc_session: String /* BUNGKUS_MC_SESSION */, event: HookEvent, usage: Option<Usage> }

/// Raw payload → HookEvent in the `hook` subcommand; a field of the wrong type is absent. Never fails.
pub(crate) fn trim(raw: &Value) -> HookEvent;

// src/agent/usage.rs — Claude statusline, Codex rollout, Pi extension numbers

pub(crate) struct Window { label: String /* "5h" | "7d" */, used_pct: f64, resets_at: Option<u64> /* unix s */ }
#[derive(Default)]
pub(crate) struct Usage {
    session_name: Option<String>,     // statusline.session_name (claude), ≤ 80 chars
    input: Option<u64>, output: Option<u64>, cache_read: Option<u64>, cache_write: Option<u64>,
    cost_usd: Option<f64>,            // None = unknown (Codex)
    ctx_pct: Option<f64>, ctx_size: Option<u64>,
    limits: Vec<Window>,              // empty when the account has none
}

// src/app/sessions.rs — the state machine of §4.3, shared by all agents

impl Card {
    fn reduce(&mut self, event: &HookEvent, now: Instant);
    fn report(&mut self, usage: Usage);
}
```

`app.rs` assembles a launch: it fills Claude settings, Codex hook args or
the Pi extension path, calls `agent::argv`, and adds
`BUNGKUS_MC_SESSION` (always), `BUNGKUS_MC_SOCK` (when available) and
`BUNGKUS_MC_EXE` (hooked Pi). `Model::hook` decodes a `Wire` and calls
`Card::report` or `Card::reduce`. Limits are kept per agent in
`Kind::ALL` order (`store::state::Limits`).

Adding an agent is **not** one match arm: add a `Kind` variant; launch and
observation integration; branches in `app/`, `store/` and `ui/`; tests,
goldens, security and architecture docs. No capability registry: three
variants do not justify one. Per-agent persisted limits use a vector so an
older two-entry file upgrades without losing figures.

### 5.1 Claude (`claude.rs`)

- **New:** `claude --session-id <uuid> --settings <json> [--model <id>] [--name <name>] -- <prompt?>`
- **Worktree (issue #106):** a fresh Claude session started in a project
  where another mc session already runs gets `--worktree
  <project-name>-<session-id>` (`bungkus-mc-3ec9`: the project folder's
  name as a slug, then the four characters of the card's `#` id)
  (config `worktrees`, default on; only in a repository with a commit,
  never at the workspace root, never for a resume or the past-session
  picker). Claude makes it under `<project>/.claude/worktrees/<name>` on
  branch `worktree-<name>` and locks it. The name is kept on the card and
  in `sessions.json` (`worktree`), and a resume passes the same
  `--worktree <name>` so it continues there, not in the main checkout.
  Forgetting the card, and `c` on a project, run `git worktree unlock` then
  `git worktree remove` without force (fixed argv): git refuses a worktree
  with modified or untracked files, and the branch stays. `c` skips any
  worktree a card runs in, one a stopped card can resume into unless its
  commit is already in the default branch (`git merge-base --is-ancestor`
  against `origin/HEAD` as of the last fetch, else the main checkout's
  `HEAD`; mc does not fetch, and a squash merge does not count), and one an
  outside agent session runs in.
  The removal runs on its own thread (a worktree with dependencies takes
  seconds to delete) with git in its own process group, so mc stays
  responsive and a closed terminal does not leave a half-deleted worktree.
- **Resume:** `claude --resume <id> --settings <json> [--model <id>]` in the
  stored `cwd` (never together with `--session-id`; unit test covers both).
  `--name` is not repeated on resume. `--fork-session` follows the id
  when the session continues as a new one under the launch folder.
- **Past sessions:** `claude --resume --settings <json>` (no id, no
  `--session-id`, no `--name`) opens Claude's own list.
- **Cloud sessions, to this machine:** `claude --teleport [<id>] --settings
  <json>` (no `--session-id`, no `--name`) continues a cloud session as an
  ordinary local card: the one with `<id>`, or one picked in Claude's own
  list (VERIFIED, 2.1.294: hooks fire before and after the pick, with one
  session id throughout). Teleport checks out the cloud session's branch
  in the folder, so it never gets a worktree and is refused while a
  session runs in the project.
- **Cloud sessions, new:** the picker's `mode` row set to `cloud` runs
  `claude [args] --cloud=<prompt> --settings <json>`: the prompt is part of
  that one argument, and there is no `--session-id`, `--model`, `--name`,
  `--add-dir` or instructions (the cloud machine has none of them). The
  picker refuses an empty prompt and one that is only a session id or
  address, which Claude would attach to. The command prints the session's
  address and exits (VERIFIED, 2.1.295), so the card wraps within seconds;
  it is marked `cloud`, and on exit mc reads the `session_…` / `cse_…` id
  off its screen (`agent::cloud_id`, the rows joined because a narrow pane
  breaks the address). `r` on that card teleports that id as a new card;
  the cloud card stays and is never resumed at start-up. `sessions.json`
  keeps `cloud` and `cloudSessionId`.
- mc cannot push a running session to the cloud (the CLI has no such
  command) and shows no state for a cloud session: nothing reports it
  without a token.
- `<json>` is built with `serde_json`, passed as one argv element;
  contains only `hooks` (synchronous) and `statusLine` (§6.2). Hook
  command = `'<std::env::current_exe() → canonicalize, POSIX single-quoted>' hook`
  — tested with a path containing a space and `'`.
- Events: `SessionStart, UserPromptSubmit, PreToolUse, PostToolUse,
  SubagentStart, SubagentStop, Notification, Stop, SessionEnd`.
- `--settings` hooks **merge** with the user's own hooks (VERIFIED).

### 5.2 Codex (`codex.rs`)

- **New:** `codex -c 'hooks.<Event>=[{…}]' … [-m <model>] -- <prompt?>` —
  per-launch hook injection via `-c` works (VERIFIED). Events: `SessionStart,
  UserPromptSubmit, PreToolUse, PostToolUse, PermissionRequest,
  SubagentStart, SubagentStop, Stop, SessionEnd`.
- **Resume:** `codex resume <uuid>` with the same `-c` hooks; `codex
  resume` without an id opens Codex's own list. Never `resume --last`. If hooks are not trusted the card says
  `not resumable — hooks off`.
- Trust: Codex only runs hooks the user approved, and records the trust
  against the hook definition's hash. **Verified in M6 (Codex 0.159.2):**
  on the first launch with mc's `-c` hooks Codex itself shows "Hooks need
  review · 9 hooks are new or changed" in the pane (answered through
  INTERACT: "Trust all and continue"), and a restart with the
  byte-identical definition goes straight to the prompt. So there is **no
  `setup codex`** subcommand. The definition changes when mc's executable
  path does (a new install location asks once more). A session whose
  hooks never report reads `hooks not trusted · /hooks in codex` after
  10 s. **Never `--dangerously-bypass-hook-trust`.**
- Recorded payloads: `src/agent/testdata/codex/session.jsonl` (scrubbed;
  the prompt and the encrypted spawn message removed) and
  `rollout.jsonl` (the session's three `token_count` records plus decoys).

### 5.2a Pi (`pi.rs`, `pi-extension.js`)

- **New:** `pi --extension <mc.js> [--model <id>] --session-id <uuid>
  [--name <name>] -- <prompt?>`.
- **Resume:** `pi --extension <mc.js> [--model <id>] --session <id>`;
  `pi --extension <mc.js> --resume` opens Pi's own picker. Pi's documented
  session-id alphabet is validated before an id reaches argv.
- `<mc.js>` is bundled into the binary, atomically written 0600 under mc's
  verified 0700 runtime directory, and loaded for this launch only. No Pi
  config is changed. The extension uses documented lifecycle APIs and
  spawns `BUNGKUS_MC_EXE pi-hook` with fixed argv and a 2 s kill timeout.
- Normalized events: `session_start` → `SessionStart`,
  `before_agent_start` / `ui_prompt_end` → `UserPromptSubmit`, tool
  execution start/end → `PreToolUse` / `PostToolUse`, `ui_prompt_start` →
  `Notification{agent_needs_input}`, `agent_settled` → `Stop`.
  `session_info_changed` updates the card title. Pi exposes no native
  subagent lifecycle, so no subagent tree is claimed.
- Assistant `message_end` sends only cumulative numeric token/cache/cost
  totals, context percent/window and the session name. Message content,
  tool arguments/results and session files never cross the extension
  boundary. There are no Pi plan-limit windows.

### 5.3 Session names (decided: the card title is the session's own name)

| Source | Claude Code 2.1.285 | Codex 0.153.4 | Pi 1.4.0 |
|--------|---------------------|---------------|----------|
| set at launch | `-n, --name <name>` — mc passes the picker's name | no launch flag; mc keeps the name for its card only | `--name <name>` |
| read live | status line `session_name`; `SessionStart.session_title` | no approved live source | extension `session_info_changed.name` and `pi.getSessionName()` |
| renamed inside the agent | `/rename`; the next status line updates mc | not visible to mc | extension event updates mc |
| auto-generated title | Claude-generated title may reach `session_name` | — | — |

Resolution order: live `session_name` → `session_title` → the picker's
name → first prompt line → `untitled`. Stored in `sessions.json` as
`name` + `nameSource`.

### 5.4 What is fragile and where it is contained

| Fragile | Blast radius | Containment |
|---------|--------------|-------------|
| Hook field renamed | Card shows less | every field `Option`/`default`; recorded-payload tests |
| FIFO description pairing | description on a sibling | corrected by `background_tasks` |
| CLI flags | launch fails | flags exist only in `agent::argv`; CI smoke greps `--help` |
| Codex hook trust | Codex card "output only" | detection + hint; PTY unaffected |
| statusLine schema | Claude usage shows `-` | fields optional |
| Codex rollout `token_count` shape (internal) | Codex usage shows `-` | one module, tolerant structs, fixtures (§6.3) |
| Pi extension API or usage shape | Pi card becomes output-only or shows `-` | one bundled file, optional numeric fields, fixture and real launch smoke |
| Process-tree parsing (`ps` format, `/proc`) | descendants not listed/killed | fixture tests per OS; the kill list is never *wider* on parse failure |
| `alacritty_terminal` API on a minor bump | build break | one module (`term`); exact-minor pin; `Cargo.lock` |
| Jev API/schema change | routing falls back | one module, timeout, fake-server tests (§13) |

### 5.5 MCP servers on the card (`mcp.rs`)

A card lists the MCP servers its session has used (DESIGN §5.2). No
supported agent reports a complete connected-server list, so
`agent/mcp.rs` watches tool events: a `PreToolUse` whose `tool_name` is
`mcp__<server>__<tool>` marks `<server>` (less Claude's `claude_ai_` /
`plugin_` prefix) as in use for the rest of the session. claude.ai
connectors and plugin servers show the same way, from their first tool
call. The agents' config files are not read.

Rules:

- **Names only**, sanitised, cut to 24 characters, sorted, at most 12 per
  card.
- **Used, not "connected" or "configured".** A server shows only once a
  tool call named it; nothing is persisted.

## 6. Usage figures — sources, verified vs assumed

| Number | Claude Code 2.1.285 | Codex 0.153.4 | Pi 1.4.0 |
|--------|---------------------|---------------|----------|
| tokens (session) | status line `context_window.total_input_tokens/total_output_tokens`; current input includes cache | rollout `token_count.info.total_token_usage` | extension totals assistant `message_end.usage`; displayed input includes direct + cache read + cache write |
| tokens (per subagent) | not exposed | not exposed | not exposed |
| cost | status line `cost.total_cost_usd` | none → `-` | extension `usage.cost.total` |
| context % | status line `context_window.used_percentage` | model window + last usage → computed | `ctx.getContextUsage().percent` |
| plan limits | status line `rate_limits` | `token_count.rate_limits` | not exposed → no Pi limit group |
| hook/extension carries usage? | no | no | yes, numeric summary only |

### 6.1 Decision (owner, updated 2026-10-23)

Claude gets usage from the status line; Codex from rollout `token_count`
records; Pi from mc's extension. Claude and Codex limits feed the getah
bar per vendor (DESIGN.md §6.1). Per-subagent tokens are not shown.

### 6.2 Claude status line delivery (`bungkus-mc statusline`)

`--settings` sets `statusLine` for the session and **displaces the user's
own status line** (VERIFIED). To keep the user's status line working:

1. **Resolve** the user's effective `statusLine` object at launch from
   `<cwd>/.claude/settings.local.json`, `<cwd>/.claude/settings.json`,
   `${CLAUDE_CONFIG_DIR:-~/.claude}/settings.json` (first hit wins).
   Malformed JSON = no status line there; a resolved command that is our
   own `statusline` is dropped (recursion guard); managed settings are not
   readable and would override ours anyway (usage then `-`). Project/local
   settings are repo-controlled; running their command is acceptable
   because Claude's workspace-trust gate precedes any status-line
   execution and Claude would run the same command without mc.
2. **Inject** `{"type":"command","command":"'<exe>' statusline",
   "padding": <user's>, "refreshInterval": <user's, or 30 when none>}`.
   30 s keeps `rate_limits` fresh; it also means the user's own command now
   runs every 30 s — documented; their `refreshInterval: 0` is honoured.
3. **Run**: `bungkus-mc statusline` reads stdin up to 1 MiB. Concurrently
   (one thread, joined with a **≤ 200 ms budget** that never delays the
   user's line) it forwards a `Usage` line (`session_id, session_name,
   cost, context_window, rate_limits` — nothing else) to the socket. Then
   it runs the user's command with `Command::new("sh").args(["-c", cmd])`,
   `stdin` piped from the buffer, `stdout` inherited, `stderr` null, and
   exits with its status. Whether Claude uses `sh` or `$SHELL` is an M5
   check. No user command → print nothing. Stdin > 1 MiB → passed through,
   not forwarded.
4. Same silence rules as `hook`.

Token semantics, **settled in M5** by a recorded two-turn session (Claude
Code 2.1.285, `src/ipc/testdata/statusline*.json`): `total_input_tokens`
includes cache (it equals `current_usage.input_tokens +
cache_creation_input_tokens + cache_read_input_tokens`) and is **per
request, not cumulative** — about 46k after both the first and the second
turn — so it is the current context size, and `used_percentage` is that
over `context_window_size`. `total_cost_usd` is cumulative. The card's
token figure is therefore "the last request's input + output", and the
expanded card's `used` is `total_input_tokens`.
`used_percentage`/`current_usage` are `null` before the first reply (→ `-`);
`context_window_size` varies (200k, 1M observed). Limits past `resets_at`
without a fresher report are shown dimmed as stale. Whether Claude
itself runs status-line commands through `sh` or `$SHELL` is still
unverified; the wrapper uses `sh -c`, which ran the owner's bash-invoking
command unchanged.

### 6.3 Codex usage reader — the one transcript exception (approved)

- **One module:** `agent/codex_usage.rs`. Nothing else in mc opens a
  transcript.
- **Input:** the `transcript_path` from Codex's own `SessionStart` hook,
  validated: `Path::canonicalize` on both the path and
  `${CODEX_HOME:-~/.codex}`, then `resolved.strip_prefix(&codex_home)`
  must succeed (component-wise, so `~/.codex-evil/…` does not pass and
  `..` cannot appear after canonicalisation), extension `jsonl`. The file
  is opened read-only with `OpenOptions::custom_flags(OFlags::NONBLOCK)`
  and the **open file's** `File::metadata()` (an fstat on the fd, not a
  path lookup) must report a regular file. Anything else → reader disabled
  for that session, usage `-`.
- **Read-only, tail only, capped.** Poll every 1 s (`metadata().len()`;
  on shrink restart from 0); `read_at` from the last offset, at most
  256 KiB per poll (a larger burst skips ahead to the newest 256 KiB); on
  attach, start from `max(0, len − 256 KiB)`. Lines split on `\n`; **after
  any skip-ahead the bytes up to the first `\n` are discarded**; a partial
  trailing line is carried to the next poll, and a carry buffer that
  reaches 256 KiB without a `\n` is dropped up to the next `\n`.
- **Only `token_count` records.** A line is first prefiltered with a
  byte search for `"token_count"`; only lines that pass are
  `serde_json::from_slice`d into a fixed tolerant struct (`type`,
  `payload.type`, and the fields below; unknown fields ignored). A line is
  kept only if `type == "event_msg"` and `payload.type == "token_count"`.
  Extracted: `payload.info.total_token_usage.{input_tokens,
  cached_input_tokens, output_tokens}`, `payload.info.last_token_usage.
  total_tokens`, `payload.info.model_context_window`,
  `payload.rate_limits.{primary,secondary}.{used_percent, window_minutes,
  resets_at}` (`resets_at` is **unix seconds**). All optional; `info` or
  `rate_limits` may be `null`. Watch items seen in 0.153.4: a top-level
  `token_usage_record` line type and a `cache_write_input_tokens` field in
  `turn.completed` usage — if `token_count` disappears, the reader degrades
  to `-` and these are the candidates.
- **Tolerant.** Malformed JSON → line skipped; any I/O error → reader
  stops, card shows `-`, one `debug_log!` line. Never an error to the user.
- **Never stored.** Only the resulting `Usage` (numbers) is kept.
- **Tests:** fixtures (`testdata/codex/rollout-*.jsonl` scrubbed to
  `token_count` + decoy lines), path-validation cases, truncation/shrink,
  partial line, `null` info/limits, prefilter counting decoder.
- **Milestone:** M6.

### 6.4 Pi extension usage

The bundled extension accumulates assistant-message `usage.input`,
`output`, `cacheRead`, `cacheWrite` and `cost.total` for this process
launch, and reads current context through documented
`ctx.getContextUsage()`. It sends only those numbers and the session name
to `pi-hook`; the Rust bridge rejects non-numeric, negative, non-finite
and overflowing values, applies the shared title bound, and emits
`Usage`. It never opens Pi's session file or forwards a message.

## 7. State and config storage

| What | Path | Mode |
|------|------|------|
| config | `${XDG_CONFIG_HOME:-~/.config}/bungkus/mc/config.json` | 0600, dir 0700 |
| state | `${XDG_STATE_HOME:-~/.local/state}/bungkus/mc/sessions.json` | 0600, dir 0700 |
| the ding (written on first use, `sound`) | `${XDG_STATE_HOME:-~/.local/state}/bungkus/mc/ding.wav` | 0600 |
| routing consent | `${XDG_STATE_HOME:-~/.local/state}/bungkus/mc/consent.json` (`{"routing": "2026-09-30T…"}`) | 0600 |
| debug log (`--debug` only) | `${XDG_STATE_HOME:-~/.local/state}/bungkus/mc/mc.log` | 0600 |
| socket | `clean(${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}})/bungkus-mc-<uid>/<pid>.sock` | dir 0700, sock 0600 |
| bundled Pi extension | `clean(${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}})/bungkus-mc-<uid>/pi-bungkus-mc.js` | 0600 in the verified 0700 runtime dir |
| workspace overrides | `<workspace>/.bungkus-mc/config.json` (hand-edited; the settings screen writes its `defaultAgent`) | the user's; 0600, dir 0700 when mc creates them |
| workspace instructions | `<workspace>/.bungkus-mc/CLAUDE.md`, `<workspace>/.bungkus-mc/AGENTS.md` (read only) | the user's |
| update-check cache | `${XDG_CACHE_HOME:-~/.cache}/bungkus-mc/latest-release` (macOS: `~/Library/Caches`, matching bungkus-cli's `os.UserCacheDir`) | 0600 |

**The workspace's own folder.** `<workspace>/.bungkus-mc/` holds what is
specific to one workspace; mc reads it at start and on every workspace
switch, and writes one key there: the settings screen saves the default
agent as `defaultAgent` when asked to keep it "for this workspace only"
(other keys and their order are kept; choosing "all workspaces" removes
the key). A hidden folder is never listed as a project.

- `config.json` overrides the global file for that workspace, key by key:
  `defaultAgent`, `worktrees`, `notify`, `cleanup.keep`, and it holds the
  workspace's `groups` (lists of project folder names, written by `g`). An unset key keeps
  the global value; a file that cannot be parsed sets nothing and the
  message line says so. Every other key is ignored there: what mc runs
  (`agents.*.command`/`args`) and what belongs to the terminal (panes,
  mouse, icons, motion, the exit chord, theme) stay global.
- **Instructions.** Every session mc starts or resumes gets one instruction
  text: mc's built-in rules, then a "Related folders" section listing the
  other members of the project's group, then the workspace's own file
  (`CLAUDE.md` for Claude; `AGENTS.md` for Codex and Pi, first 64 KiB),
  which has the last word. Related folders are also passed as `--add-dir`
  to Claude and Codex; Pi has no such option, so it receives only the
  instruction list. `"instructions": false` leaves the built-in rules out;
  workspace files still apply. Claude and Pi receive one
  `--append-system-prompt <text>` argv pair. Codex receives
  `-c developer_instructions=<TOML string>`. All three add to the
  instruction files they read from the project. Sessions started outside
  mc get none.

`config.json` (all keys optional; workspace can also be the first CLI argument):

```json
{
  "workspace": "/Users/me/Works/OSBR",
  "defaultAgent": "claude",
  "theme": "auto",
  "editor": "nvim",
  "background": "paint",
  "motion": true,
  "icons": "auto",
  "mouse": true,
  "notify": "bell",
  "sound": true,
  "interactExit": "ctrl-\\",
  "worktrees": true,
  "instructions": true,
  "ghConfigDirs": { "~/Works": "~/.config/gh-work" },
  "agents": {
    "claude": { "command": "claude", "args": [] },
    "codex":  { "command": "codex",  "args": [] },
    "pi":     { "command": "pi",     "args": [] }
  },
  "cleanup": { "keep": ["postgres"] },
  "routing": {
    "enabled": false,
    "apiKeyCommand": ["security", "find-generic-password", "-s", "typesafe", "-w"],
    "tiers": {
      "claude": { "quick": "haiku", "standard": "sonnet", "deep": "opus" },
      "codex":  { }
    }
  }
}
```

mc writes `config.json` in one place only: the setup wizard and the
settings screen (DESIGN.md §5.8) save `workspace`, `defaultAgent`, `theme`,
`icons` and `editor` (removed when unset). `--icons` is for one run and is
never saved: a save keeps the stored `icons` unless the settings screen's
`icons` row was changed, which also ends the flag for that run. The file is read as a `serde_json::Value` (with `preserve_order`),
those five keys are set, and it is written back atomically (temp file +
`rename`, 0600): every other key, and the key order, survive. A file that
is not a JSON object is never replaced; the save fails with a message.
Consent is still recorded in the state dir, not in config. The Jev model id (`jev-latest`), the
request budget (1.5 s) and the confidence floor (0.6) are `const`s in
`route`; consent lives in the state dir.

`sessions.json` (array; atomic temp + rename):

```json
[{ "id": "m-7c5d", "agent": "claude", "project": "kedai-web",
   "cwd": "/Users/me/Works/OSBR/kedai-web", "agentSessionId": "5f1c…",
   "transcript": "/Users/me/.claude/projects/…/5f1c….jsonl",
   "name": "write proposal", "nameSource": "session_name", "status": "wrapped",
   "model": "haiku", "modelSource": "routed", "routeConfidence": 0.82,
   "startedAt": "2026-09-30T13:41:02+09:00", "endedAt": "…",
   "toolCalls": 38, "subagents": 2,
   "usage": { "in": 486000, "out": 13000, "costUsd": 1.42, "ctxPct": 37 } }]
```

Workspace (decided): one directory; **a project is a direct child directory
that contains `CLAUDE.md`, `AGENTS.md` or `.git`** (file or directory,
checked with `fs::metadata`, so symlinked markers count). Dot-dirs
skipped, symlinked child directories followed, names sanitised, sorted by
name. No recursion, no project file.

## 8. Concurrency rules

1. **The UI thread owns all state** (`app::Model`). Every other thread is
   an I/O source that sends `AppEvent` over one `mpsc::Sender` clone and
   otherwise touches nothing shared. No `Arc<Mutex<_>>` in stage 1 unless
   a channel is clearly worse (then document the lock order).
2. `alacritty_terminal::Term` instances live in the model and are advanced
   and read only on the UI thread (M3 may move them behind a mutex on a
   pump thread if the flood check fails, §4.1). The reader thread sends
   bytes; it never touches the `Term`.
3. PTY readers send on a **bounded** `SyncSender` (64 × 32 KiB) and block
   when it is full — that is the backpressure. `std::sync::mpsc` has no
   unbounded clone of a sync channel, so every other source (input, exits,
   later hooks) shares the same bounded channel; they are rare and the UI
   thread drains everything on each wake-up.
4. Each session has one **writer thread** owning the PTY writer, fed by an
   unbounded `Sender<Vec<u8>>`; the UI thread only `send`s to it (keys,
   paste, mouse, the Term listener's query replies) and never blocks on the
   PTY.
5. The child waiter (`Child::wait` on its own thread) sends `ChildExited`
   on reader EOF/EIO or 500 ms after `wait` returned, whichever is first
   (§4.1), so a descendant holding the slave open cannot hide an exit.
6. Socket: `UnixListener::accept` on one thread; one line per connection,
   2 s read timeout, close; the line is sent as an event and parsed on the
   UI thread.
7. The Codex usage tailer and the process-tree scanner are threads that
   sleep between bounded reads (≤ 256 KiB / one `ps`) and send one event
   each; they exit when the session ends or the last session stops.
8. No `thread::sleep` on the UI thread. The loop blocks in
   `recv_timeout(deadline)` with `deadline = min(next animation tick, each
   Term's sync_timeout())`, then drains with `try_recv` and renders once;
   the 350 ms animation tick exists only while something animated is
   visible and `motion` is on; the mascot strip is three rows of the
   output pane the PTY never gets, so drawing it needs no per-frame check
   of the agent's screen.
9. Shutdown (§3.2) runs on the UI thread with a "stopping…" render between
   steps (the waits are short and bounded); the raw-mode guard's `Drop`
   restores the terminal last.

## 9. Crate layout

```
Cargo.toml, Cargo.lock, rust-toolchain.toml (stable 1.97), rustfmt.toml, clippy.toml, deny.toml
src/
  main.rs            # lexopt parsing → subcommand; anyhow at this level only; panic hook restores the terminal
  app.rs, app/       # the event loop and Model: mode/focus, sessions, dirty flag, ticks, AppEvent
  ui/                # panes, dialogs, first run, keymap.rs (single source of keys/help), theme.rs (token spec impl),
                     # mascot.rs (pixel maps, frames, moods), sanitise.rs (the one string sanitiser)
  term/              # session.rs (PTY + Term + reader/writer/waiter threads; query replies OSC 10/11, CSI 14 t), keys.rs (encoder, from the spike), screen.rs (cell allowlist → ratatui buffer)
  agent/             # mod.rs (Kind, Launch, argv), usage.rs (Usage), claude.rs, codex.rs, pi.rs + pi-extension.js, codex_usage.rs, mcp.rs; testdata/{claude,codex,pi}/
  ipc/               # server.rs (UnixListener), hook.rs, pi_hook.rs and statusline.rs (the silent subcommands), wire types (HookEvent, Wire)
  proc/              # mod.rs (scan: /proc on Linux, ps on macOS), ports.rs (lsof), kill.rs, keep rule, usage.rs (the `A` activity sample)
  route/             # M9, not built yet: Jev tier judgement → model id, key runner, secret-shape guard, consent
  store/             # mod.rs (XDG paths, atomic writes), config.rs, state.rs (sessions.json, limits.json), debug.rs (the ~20-line debug_log! macro → 0600 file under --debug)
  update.rs          # release check + `update` subcommand (follows bungkus-cli's updater: `curl` lookup, then `install.sh`)
  external.rs        # agent sessions running outside mc, shown read-only (§3.4)
  workspace.rs       # project dir scan
install.sh           # bungkus-cli's script, REPO/BIN_NAME changed
```

One binary crate; no workspace until a second crate exists.

## 10. Modes and focus

```
            l / → / tab / enter-on-session / click output
 NORMAL ────────────────────────────────────────────────▶ INTERACT (output pane focused)
 (projects | sessions pane)                                every key → PTY, except interactExit and ctrl-z
        ▲                                                     │
        │  interactExit (ctrl-\) → sessions pane focused       │
        │  click on projects/sessions pane → that pane         │
        │  session process exits → sessions pane               │
        └──────────────────────────────────────────────────────┘
 FILTER = NORMAL with a text input capturing printable keys (sessions/projects pane)
```

There is no NORMAL state for the output pane (decided): its focus *is*
INTERACT. `z` (zoom) is orthogonal to mode. The keymap is one table of
bindings grouped per pane and mode (`ui/keymap.rs`); help, the getah bar
and the per-pane uniqueness test are generated from it. The sessions pane
lists the selected project's sessions; the sidebar badges carry the other
projects' worst state; `!` searches all projects for the next needs-you
session, switches the sidebar selection, selects the card and enters
INTERACT. `n` targets the selected project.

## 11. Relationship with bungkus-cli

| Option | Pros | Cons | Stage 1? |
|--------|------|------|----------|
| A. Separate repo + binary; **share by spec and script**, not by code | zero coupling, own cadence, own language | two implementations of the palette | **Yes** |
| B. Shared module | one source of truth | impossible across Go and Rust without FFI | no |
| C. `bungkus-cli mc` subcommand | one install | would force mc into Go | no (decided: Rust) |
| D. Monorepo | shared CI | breaks bungkus-cli's conventions; two toolchains in one tree | no |
| E. `bungkus-cli mc …` exec shim (git/kubectl style) | discoverability, ~20 lines of Go | it is a shim | after mc's first stable release |

**Decided: A now, E later.** Since mc is Rust, nothing is copied from the
Go code any more:

- **The repo is public** (owner decision, 2026-10-01; it was private
  before, when releases went through `gh`). As bungkus-cli: install with
  `curl -fsSL https://raw.githubusercontent.com/osbrjp/bungkus-mc/main/install.sh | bash`.
- The updater (`src/update.rs`: latest-release lookup with an hourly 0600
  cache, semver compare, `update --check`, re-running the installer)
  follows bungkus-cli's `pkg/update.go`, with the same
  `BUNGKUS_NO_UPDATE_CHECK`. The lookup runs `curl -fsSL --max-time 3`
  against `api.github.com/repos/osbrjp/bungkus-mc/releases/latest` (fixed
  argv, 64 KiB cap) and reads `tag_name`; an update downloads `install.sh`
  from `main` with curl and runs it with `bash`, `BUNGKUS_MC_VERSION` set
  to the tag. `U` in the TUI does the same quietly, then restarts mc.
  `bungkus-mc uninstall [--purge] [--yes]` removes the binary and its
  `bkmc` link (and with `--purge` mc's config, state and update cache),
  after listing them and asking.
- **No sudo by default** (bungkus-cli v1.9.1 practice, like uv, rustup,
  bun, deno and Claude Code). `install.sh` picks the folder in this order:
  `BUNGKUS_INSTALL_DIR`; else the folder of the existing binary
  (`BUNGKUS_CURRENT_BIN`, which `bungkus-mc update` sets to the running
  binary's canonical path, else `command -v bungkus-mc`, symlinks
  resolved); else `~/.local/bin`. If that folder is not writable and
  `~/.local/bin` comes earlier on `PATH`, it installs there instead (the
  new copy shadows the old one) and prints `sudo rm <old path>` to remove
  the old copy; otherwise it uses sudo in place. A folder not on `PATH`
  gets the one line to add for fish, zsh and bash. The logic lives in the
  installer, so older clients get it on their next update.
  `BUNGKUS_INSTALL_DRY_RUN=1` prints the decision and exits before any
  network call; `tests/install.rs` covers the six cases with fake `PATH`
  folders.
- `install.sh` starts from bungkus-cli's script with `REPO=osbrjp/bungkus-mc`
  and `BIN_NAME=bungkus-mc`. It is attached to every release, and fetches
  the latest tag from the GitHub API and the binary and `checksums.txt`
  with `curl` (SHA-256 verified). One addition: after installing, it creates the
  short command `bkmc` as a symlink next to the binary, but only if nothing
  named `bkmc` is already on `PATH` or in the install dir. Otherwise it
  prints one line suggesting `alias bkmc=bungkus-mc` and leaves the existing
  command alone. The release workflow is the same four-workflow
  shape, with the build job in Rust (TECH_STACK.md).
- The **palette is shared as a token spec** — the tables in DESIGN.md §2
  — implemented twice: bungkus-cli `internal/tui/styles.go` (Go, the owner
  is doing it) and mc `src/ui/theme.rs`. A token-table test in each repo
  compares its implementation with the spec, so drift is caught in CI on
  both sides. Both ship together (owner decision).
- The `bungkus-cli mc` PATH-exec shim is language-agnostic and unchanged.
- Both SECURITY.md files say the installer script is shared and fixes to it
  apply to both repos. Stage 2: `N` runs `bungkus-cli`'s wizard in the
  output pane (zero coupling).

## 12. Terminal compatibility strategy

| Concern | Handled by | Our part |
|---------|-----------|----------|
| colour depth, `NO_COLOR`, tmux RGB | our own detection (`COLORTERM`, `TERM`, `NO_COLOR`, `CLICOLOR_FORCE`, `TERM_PROGRAM`), ~30 lines | `Color::Rgb` painted set at TrueColor; **declared** `Color::Indexed` values at 256/16 (DESIGN.md §2); `background: "terminal"` forces the fallback |
| kitty keyboard vs legacy (host) | `ratatui::crossterm` `PushKeyboardEnhancementFlags(DISAMBIGUATE_ESCAPE_CODES)` when supported | never bind protocol-only keys; the exit chord is a C0 byte |
| kitty keyboard toward the agent | our encoder (`term/keys.rs`) driven by the emulator's kitty mode stack (M3) | — |
| mouse | `ratatui::crossterm` `EnableMouseCapture` | `mouse: false`; wheel = scrollback; forwarded to the agent when it enabled mouse modes; modifier-drag for selection documented |
| synchronized output | `BeginSynchronizedUpdate`/`End…` per frame (host side); alacritty's `sync_timeout()` + `stop_sync()` for the agent side (§4.1) | — |
| OSC 8 | not emitted by ratatui; header link written raw only where supported | stripped from agent output |
| Nerd Font / glyphs | the terminal's font is undetectable; `icons: auto` looks for a file or folder named `*nerd*` in the font folders (`~/Library/Fonts`, `~/.local/share/fonts`, `~/.fonts`, `/Library/Fonts`, `/usr/local/share/fonts`, `/usr/share/fonts`, 3 levels deep), skipped on a non-UTF-8 locale and over SSH | `ascii`; the `icons` setting overrides; borders follow the locale |
| light/dark | one OSC 11 query at start, reply awaited with `rustix::event::poll` on stdin (200 ms) before the input reader starts (§3.1) | `theme` setting |
| notifications | OSC 9/99/777 raw writes by terminal, BEL fallback; title via OSC 2 with XTWINOPS push/pop; the ding through `afplay` / `pw-play` / `paplay` / `aplay` (`app/ding.rs`), BEL when none is there or over SSH | `notify` and `sound` settings |
| tmux / zellij | `TERM=tmux-256color`; OSC 8 ≥ 3.4 | test matrix |
| Apple Terminal | 256 colours, no OSC 8, no kitty keys | must be fully usable — the floor |
| resize storms | coalesce `Resize` events to one per frame | debounce PTY resize by one frame |

Release test matrix: kitty, Ghostty, iTerm2, WezTerm, Alacritty,
Terminal.app, tmux 3.4+ (plain and with vim-tmux-navigator), zellij 0.4x
(default and lock mode), VS Code and Cursor terminals, Warp; keyboards US,
JIS, German. Each: colours, `gg`/exit chord, wheel scroll, resize, INTERACT
with `claude`, `codex` and `pi` (permission prompt answered via passthrough),
`NO_COLOR=1`, `--icons unicode`, non-UTF-8 locale, BEL/desktop
notification; plus the `spikes/cases/` corpus replayed by `compare.py`
against tmux.

## 13. Model routing with TypeSafe Jev (opt-in, off by default)

**An optional add-on (owner, 2026-09-30).** With `routing.enabled` absent
or false (the default) no routing code runs at all: no request, no consent
dialog, no key lookup (`apiKeyCommand` never runs), and no "routed / not
routed" wording on cards or in the `n` picker, which shows the plain model
choice. mc then looks exactly as if the feature did not exist. Enabled but
without a key (`TYPESAFE_API_KEY` unset and `apiKeyCommand` unset, failing,
timing out or printing nothing): routing is skipped silently for that
start and the agent's default model is used, with no dialog, toast or
retry of the key command within the process; the card reads plain
`default`, the settings screen shows one line `Jev: no key — routing
skipped`, and the debug log records the reason. The setup wizard never
asks about Jev; it lives only on the settings screen as an add-on toggle
with a key hint. Tests: disabled = zero side effects (no process, socket
or HTTP); enabled without a key = no request, default model.

Goal (owner): pick a cheaper model for easy tasks. Where mc can do that:
only where it sees prompt text — **the optional start prompt at `n`, and
nothing else** (resume is not routed: the session already has a model).
**Keystrokes typed in INTERACT go straight to the PTY and are never
routed.** Honest ceiling: the routed model is the session's model for its
whole life (unless the user changes it inside the agent, e.g. `/model`),
so the saving is "sessions that start with a prompt run on the tier the
first prompt suggests". Sessions started with no prompt are never routed;
a misrouted hard task on a small model costs quality until the user
notices. Whether Claude's plan limits are consumed model-weighted is an
ASSUMPTION to verify.

TypeSafe facts (docs.typesafe.ai, read 2026-09-30): `POST
https://api.typesafe.ai/v1/systemone`, `Authorization: Bearer <key>`, JSON
`{state, model, questions{id:{type:"choice", instructions, criteria}}}` →
`{model, answers{id:{type, choice, probabilities, confidence}}, usage}`;
models `jev-latest` / `jev-1.13.0`; $0.042 per million input tokens,
output free (a 1 KiB prompt costs ~$0.00002); 64k context, text only;
errors 401/422/429/529; no published latency; **no Rust SDK** (Python/JS
only) → `ureq` + `serde_json`; TypeSafe states it does not train on
requests; zero-data-retention only for enterprise, standard retention per
their DPA (UNCONFIRMED period). Direct API access is early-access
(UNCONFIRMED whether a waitlist applies to new keys).

Design — `src/route/` (~200 lines including the key runner and the
secret-shape filter):

```rust
pub(crate) struct Decision { tier: Tier, confidence: f64, source: Source } // Source: Routed | Fallback | Chosen
pub(crate) fn route(cfg: &Config, prompt: &str) -> Decision                // never returns an error to the caller
```

- One `choice` question: instructions "Which capability tier does this
  software task need from a coding agent?", criteria `quick` (small,
  local, well-specified edits; questions; renames), `standard` (typical
  feature or bug work across a few files), `deep` (architecture,
  cross-cutting refactors, hard debugging, long plans), `unclear` (not a
  task, or ambiguous). State = `{"prompt": <sanitised, truncated to 4 KiB>}`
  — only the prompt, never the project name, cwd, env or history.
- Mapping `tiers[agent][tier]` → model id from config (Claude `--model`,
  Codex `-m`). `const`s: model `jev-latest`, budget 1.5 s, confidence
  floor 0.6. `unclear`, confidence below the floor **or outside `[0, 1]`**,
  a `choice` that is not a configured tier, any HTTP/JSON error, 429/529,
  a response body over 64 KiB (`take(64 * 1024)` on the reader), or the
  budget → `Source::Fallback`, agent default model. An empty tier map
  (Codex by default) → no request is made.
- **Secret-shape guard.** If the prompt contains `sk-`, `ghp_`,
  `github_pat_`, `AKIA`, `xoxb-`/`xoxp-` or `-----BEGIN`, no request is
  made and the card shows `default · not routed`.
- The user can override in the `n` picker (`Source::Chosen`). The card
  shows `haiku · routed 0.82` / `opus · chosen` / `default · routing fell
  back` (DESIGN.md §10). `sessions.json` records model, source, confidence.
- API key: `TYPESAFE_API_KEY`, else `routing.apiKeyCommand` (an argv array
  — no shell — whose stdout is the key). The command runs **once per mc
  process, lazily on the first routed start**, in its own process group
  (`std::os::unix::process::CommandExt::process_group(0)`, safe — no
  `pre_exec`, no `setsid`), `Stdio::null()` stdin (so it cannot prompt
  into our screen), stderr discarded, its own 10 s timeout after which the
  whole group is killed, stdout capped at 4 KiB and trimmed; the key is
  kept in memory for the process lifetime, never on disk, never logged.
- Consent: the first routed start shows the dialog (DESIGN.md §10); `y`
  writes `consent.json` in the state dir; `n` leaves routing enabled in
  config but every start falls back until consented (the picker shows
  `auto (not consented)`).
- Tests: a local `TcpListener` fake server for the 200 path, 401/429/529,
  malformed JSON, oversized body, confidence out of range, unknown choice,
  slow server (timeout), low confidence, empty tier map, secret-shaped
  prompt (no request); the mapping table; sanitiser/truncation; the key
  runner (timeout, cap, once-only); golden request body; resume never routes.
- Stage: **M9, the last stage-1 milestone, shipped as v0.2.0**.
