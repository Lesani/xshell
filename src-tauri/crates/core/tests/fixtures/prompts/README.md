# Permission Prompt and composer fixtures

Raw PTY output of agent Terminals that show a Permission Prompt, the agent's chat composer or
another screen, for `xshell_core::prompt` (`tests/prompt_fixtures.rs`) and the Daemon's
`tests/permission_prompt.rs` and `tests/submit.rs`. Each `<name>.raw`
is the byte stream as the Terminal's reader would see it. Its `<name>.json` sidecar says how
to read it:

```json
{
  "agent": "claude",            // or "codex": selects the extractor's markers and evidence
  "version": "2.1.296",         // the agent version the screen follows
  "cols": 100, "rows": 30,      // the screen size to feed it at
  "synthetic": true,            // true: generated; false: recorded from a real session
  "source": "…",                // how it was made
  "expect": {                   // null: the screen shows no prompt that may get buttons
    "textContains": ["…"],      // substrings of the prompt's text
    "options": ["…"]            // the labels, in order (key hints removed)
  },
  "composer": false,            // whether the screen ends with the agent's chat composer
  "images": 0,                  // composers only: the `[Image #n]` chips in its input
  "input": "…"                  // recorded composers: what was typed, as `composer_text` reads it
}
```

## Real recordings: Claude Code 2.1.337, codex-cli 0.174.0

The fixtures named `claude-2.1.337-*` and `codex-0.174.0-*` are real (`"synthetic": false`),
recorded on 2026-12-07 on Linux with logged-in agents, in a throwaway project under `/tmp`:

- `record.py <spec.json> <out>` starts the agent in a PTY of the spec's size with the
  environment the Daemon gives it (`TERM=xterm-256color`, `COLORTERM=truecolor`,
  `TERM_PROGRAM=xshell.sh`; for Claude Code `CLAUDE_CODE_NO_FLICKER=1` and
  `CLAUDE_CODE_FORCE_SYNC_OUTPUT=1`; Codex with the Daemon's `-c notify=…` and
  `tui.notification*` flags), runs the spec's steps (keys, pastes, waits for quiet output,
  the folder-trust answer) and writes `<out>.raw` and `<out>.chunks.jsonl`, which names the
  byte offset of each `cut` step.
- Each fixture is its recording's first bytes up to one cut: the screen as drawn at that
  moment. The sidecar's `source` says the flags and the cut.
- Claude Code ran with `--model haiku`, project settings only (`--setting-sources
  project,local`), except `claude-2.1.337-statusline-*`: with a user's settings that add a
  two-row `statusLine` command (and `tui: fullscreen`), which Claude Code draws between the
  input box and its own footer row. Codex ran with `-m gpt-6-luna`; the approval
  (`codex-0.174.0-exec-100x30`) with `-s read-only -a on-request`, the permission dialog
  (`claude-2.1.337-bash-100x30`) with `--permission-mode default`.
- `codex-0.174.0-composer-working-row` is the output a Mobile's live view received from a
  release xshelld running Codex (120x40), cut while `• Working (…)` showed above the
  composer.
- Scrubbed: the paths are the throwaway `/tmp` project's; the screens carry no account
  name or email (checked with `grep -a -i -E '/home/|@…\.com'` on every recording).

What they show, and the recogniser follows: Claude Code draws a no-break space (U+00A0)
after `❯` and the placeholder (`Try "…"`) faint; its footer has `esc to interrupt` while it
works, `← for agents`, `⏸ manual mode on`, `paste again to expand` after a collapsed
paste. Codex 0.174 frames its input with two rules like Claude Code, puts its status row
(`<model> <effort> · <directory> · <thread title>`) and its hints row (`← for agents · ? for
shortcuts`, `⚠ 1 warning · f2 to view`; while a draft is typed only the warnings part)
below, and the faint `Ask Codex to do anything`. Both draw the slash-command menu and the
`@` menu above the input box (`*-slash-menu`, `*-at-menu`: not the composer), the model
picker in place of it.

Phone sizes, recorded later that day with Claude Code 2.1.339 and codex-cli 0.174.0
(`make_fixtures_r5.py`; `<agent>-<version>-<what>-<cols>x<rows>`): a chat a phone opens is
60×40 on the Android emulator, about 50 columns on the narrowest phones in portrait, 120×16
in landscape. Each agent idle, with a short and a wrapped draft, busy (`./busy.sh 25`),
busy with a draft, the command and the file menu (skip-permissions session), its Permission
Prompt (asking session), and Claude Code with a user's status line (`composer-statusline*`).
At these widths:

- Codex wraps its status row at a word when the thread title does not fit
  (`codex-0.174.0-composer-working-60x40`: `… · /tmp/…/proj · Run busy.sh` / `and wait`;
  live: `… · /tmp/…/proj ·` / `Reply with ready`). Only the title (the last part) wraps,
  and Codex's hint row always follows right below. The recogniser (`composer_on`, with the
  screen model's real width and cells) reads a wrap only after a status row whose
  directory is whole, over at most two more rows that are a real word wrap of plain text
  (same indent, no ` · `, no question, option or key hint), and only with a Codex hint row
  right under them; never without the grid's width.
- Claude Code cuts its footer row at the edge with `…` (`claude-2.1.339-composer-idle-60x40`:
  `⏵⏵ bypass permissions on (shift+tab to cycle) · ← for a…`). Taken only when the `…`
  ends in the grid's last two cells (real width), the other parts are footer parts, and
  the visible start of the last part names exactly one footer part and starts no known
  dialog hint (`esc to c…` may be `esc to cancel`: refused).
- Status-line rows end in `...` (the status line's own cut) and pass as before; the
  right-aligned hint above the box and both Permission Prompts (labels wrapped over two or
  three rows, joined) read the same as at 100 columns.
- Fed in pieces, `claude-2.1.339-composer-statusline-60x40` split a `·` across two reads;
  `ScreenModel::feed` holds a valid UTF-8 character start (at most 3 bytes) back to the
  next read, and `pending` says the screen is behind meanwhile.
- An empty composer (`composer_empty_on`, the only kind a reply is typed into) shows
  nothing typed and, faint, nothing, a recorded placeholder (`Try "…"`, `Press up to edit
  queued messages`, `Ask Codex to do anything`) or Claude Code's prompt suggestion (one
  faint row with the caret on the input's first cell, seen live after a turn).

Menus, recorded the same day (each fixture's `source` says what was typed or pasted):

- Both agents draw every completion menu right above the input box: Claude Code its
  command menu (`claude-2.1.337-slash-paste`) and its file menu (`-at-popup`), Codex its
  command, file and skill menus (`codex-0.174.0-slash-paste`, `-slash-inner`, `-at-popup`,
  `-at-inner`, `-at-nobody`: "no matches" is still a menu, `-skill-picker`). With no menu
  that row is blank (Codex), or blank or one of Claude Code's right-aligned hints
  (`◐ medium · /effort`, `ctrl+g to edit in nano`). The recogniser takes the composer
  only with that row positively clear.
- No menu: a path (`*-composer-path`), a command name with arguments and the caret moved
  into it (`claude-2.1.337-composer-slash-args`), a mention with the caret inside it
  (`claude-2.1.337-composer-at-inner`; Codex opens its menu there), Claude Code's
  `Please ask @nobody` (`claude-2.1.337-at-nobody`, refused all the same, below).
- When they draw (`record.py`'s `chunks.jsonl`, the bytes fed read by read): Codex draws
  the pasted text and its menu in one frame (1–7 ms after the paste). Claude Code draws the
  text 8–14 ms after the paste and its command menu with it, but its file menu 39 ms after
  the paste (29 ms after the text, once its file search answered). The Daemon presses
  Enter 50 ms after the paste if the screen then shows the composer, so a Claude Code
  input ending in an `@` word is refused outright.
- A space after the `@` word closes it (`*-composer-at-space`: `look at @read ` pasted,
  cut 1.5 s later; `Please ask @nobody ` likewise): neither agent draws a menu, the caret
  sits past the space, and Enter sends the text as typed, the space dropped. The Daemon
  types a reply ending in an `@` word so, and the caret past a blank
  (`ScreenModel::caret_past_blank`) lifts Claude Code's `@` refusal; the rows alone, trimmed,
  do not show the space.
- A numbered draft (`*-composer-numbered`): its lines continue the input.

## The other fixtures are synthetic

No real agent session was started to make them (xshell-remote#8, lead decision D9: no
spending on an account, no network model provider). `gen_synthetic.py` builds them from what
the installed CLIs contain, read from their binaries without running a session:

- **Claude Code 2.1.296**: the dialog question `Do you want to proceed?` (and the per-tool
  ones such as `Do you want to make this edit to <file>?` and
  `Do you want to allow Claude to fetch this content?`), the option labels (`Yes`,
  `Yes, and don't ask again for …`, `No, and tell Claude what to do differently (esc)`), the
  Select component's `❯` focus marker and `n.` indexes, labels wrapping under themselves, and
  Ink's way of drawing: whole lines, the dynamic region erased (`ESC[2K ESC[1A`) and redrawn.
  Two dialog shapes: a top rule without side frame, and a round box with sides.
- **codex-cli 0.154.0**: the approval questions (`Would you like to run the following
  command?`, `… make the following edits?`), the option labels with their key hints
  (`Yes, proceed (y)`, `… (a)`, `No, and tell Codex what to do differently (esc)`), the `›`
  focus marker, and the key-hint footer `Press enter to confirm or esc to cancel`, drawn the
  way ratatui's inline viewport draws: cells placed with CUP at the bottom of the screen.

- **The chat composers** (`term.submit`): Claude Code 2.x draws its input box without sides
  (`borderStyle: "round"`, `borderLeft`/`borderRight` off: a rule of `─` above and below),
  with the prompt mark `❯` (`figures.pointer`) and the footer (`? for shortcuts`). Codex draws
  its bottom pane with the `›` mark, the placeholder `Ask Codex to do anything`, blank padding
  rows and the footer (`? for shortcuts`, `100% context left`). Screens that are not the
  composer: each agent's model picker (`Select model` / `Select Model`, a numbered list with
  its focus), Codex's list with an unnumbered `›` focus and its own footer, Claude Code's
  bash mode (`!`), a command's `[y/N]` question below the input, and a custom status line
  (the composer's footer is recognised only from the agents' own hints). An attached image
  (`term.submit` files): both agents put the chip `[Image #n]` in the input
  (`claude-composer-image`, `codex-composer-image`); while Claude Code still reads a pasted
  image its footer says `Pasting…` (`claude-composer-pasting`, not the composer).

`claude-idle` (no prompt; the older round input box with sides), `unknown-elicitation` (an MCP
form; text-only) and the composer and picker screens have `expect: null`; `composer` is true
for `claude-idle` and the `*-composer-*` screens except `claude-composer-pasting`. Regenerate with `python3 -I gen_synthetic.py .` from this directory.

What synthetic fixtures cannot show is whether the real TUIs match. Until real recordings
replace them, a composer the Daemon does not recognise refuses replies (`agent does not
accept pasted input yet`) rather than typing into something else. Until real recordings
replace them, extraction is strict (an unrecognised screen gives a text-only prompt, never
buttons), and an answer the TUI ignores is published again under a new id (the Daemon's
recheck).

## ConPTY renderings (`conpty/`, Lesani/xshell#40)

On Windows an agent draws into a ConPTY, and the Daemon reads ConPTY's own rendering of the
console, not the agent's bytes. `conpty/` holds each fixture above as ConPTY renders it: the
xshelld Windows test `conpty_renders_fixtures` (`crates/xshelld/tests/windows_submit.rs`)
draws the fixture with a console fake agent at the fixture's size and records the Daemon's
output. Their sidecars are the source's, plus `"via": "conpty"` and `"windowsBuild"`; they
are still `"synthetic": true` (synthetic screens, real rendering). The core test
`conpty_renderings_read_as_their_sources` checks on every OS that each reads as its source.

To refresh them, download the `conpty-probes-windows-latest` artifact of a CI run and copy
its `conpty-fixtures/*` here.

Real recordings of Claude Code and Codex on Windows come from the ignored test
`hitl_real_agent_probe` in the same file (on a Windows machine with a logged-in agent:
`AGENT=claude|codex cargo test -p xshelld --test windows_submit hitl_real_agent_probe --
--ignored --nocapture`). Cut its dump as in step 3 below and commit it with
`"synthetic": false, "via": "conpty"`.

## Recording real fixtures (xshell-remote#17, HITL)

On a machine with a Claude Code and a Codex login, in a throwaway directory:

1. Note the versions: `claude --version`, `codex --version`.
2. For each size (`100x30`, then `50x30` for the wrapped labels), in a terminal of exactly that
   size (`stty cols 100 rows 30`):

   ```sh
   script -q -E never -O claude-bash-100x30.raw -c 'claude'
   ```

   Ask for something that needs one permission (`list the files in /tmp` gives a Bash
   prompt), wait until the dialog is fully drawn, then press Esc and exit (`/exit`). Codex the
   same way (`script … -O codex-exec-100x30.raw -c codex`, and `make a one-line edit to
   README.md` for `codex-edits`). Claude also: an Edit prompt (`claude-edit-100x30`) and a
   WebFetch prompt with a "don't ask again for <domain>" option
   (`claude-webfetch-domain-100x30`).
3. Cut each `.raw` after the dialog was drawn and before the answer (the bytes after it are
   the answer's redraw).
4. Write the sidecar with `"synthetic": false`, the version, the size and the `expect` the
   screen shows, and replace the synthetic file of the same name.
5. The composers the same way: each agent idle (`claude-composer-idle`,
   `codex-composer-idle`), while working, with a two-line draft, and after `/model`
   (`claude-model-picker`, `codex-model-picker`); cut each after the screen was drawn. Their
   sidecars say `"composer"`. Then reply once through the bracketed paste and Enter the
   Daemon types (`printf '\033[200~hello\033[201~'`, a pause, then Enter), idle and while
   working, and note that the message is submitted once, as typed.
6. Remove the sessions this left (`~/.claude/projects/<the throwaway directory>`, the Codex
   rollout) and check that `~/.claude/settings.json` is unchanged.

### Key gate

In the same setup, answer one prompt per option by typing only that option's digit (no
Enter) and note what each agent does: whether the digit alone submits the option, and which
option it picks. Record it here:

| Agent | Version | `1` | `2` | `3` | Digit submits? |
|---|---|---|---|---|---|
| Claude Code | (to record) | | | | |
| Codex | (to record) | | | | |

If a digit only moves the focus, the extractor must send arrows from the focused option and
then Enter instead (`FoundOption::keys`); nothing else changes.

## A turn that ends on an API error

`claude-2.1.337-composer-after-auth-error` (recorded 2026-12-10 with `record.py`, 100x30, a
throwaway HOME whose OAuth access token is invalid): the prompt, then `⎿ Please run /login ·
API Error: 401 OAuth access token is invalid.` under it and the input box back with the
faint placeholder `Once fixed, resend your message`. Claude Code fired `StopFailure`
(`error: authentication_failed`) and no `Stop`, so the Daemon registers `StopFailure` as
finished. Claude Code draws its caret here as the inverse first letter of the placeholder;
the recogniser reads that `O` as typed input (a reply is held, not typed: a known gap,
pinned in `composer_text_is_the_input_alone`).

## Claude Code 2.1.339's notices above the input box

`claude-2.1.339-update-notice-*` (recorded 2026-12-09 with `record.py`, 60x40 and 100x40)
ran the 2.1.339 binary while 2.1.340 was installed, so its native auto-updater drew
`✔ Update installed · /restart to apply` right-aligned above the input box. Claude Code
joins the items of that row with ` · ` (the effort hint `◐ medium · /effort`, the login
notice `Your login expires in 1 day · run /login to renew`, the update notice) and cuts
items with `…` when the row is narrow (`-effort-cut-60x40`, `-login-cut-60x40`). The
recogniser accepts such a row only with Claude Code's own footer below the box.

## Mid-turn screens (`*-midturn-*`, Lesani/xshell#169)

Real recordings of a running turn (recorded 2026-12-10 on Linux with `record.py`, Claude
Code 2.1.341, codex-cli 0.175.0, pi 1.8.0; 100x30, 60x40 and 50x40, Pi 100x30 and 60x40;
`TZ=UTC`, so no local time zone shows; the account's usage figures, its reset dates and
Pi's quota line were replaced with synthetic values of the same byte length, `42%` and
`Jan 11, 9am`, so offsets and reads are unchanged). Claude Code and Codex fixtures are
here with the others (`Fixture::all` reads them); Pi's, and every recording's read log,
are in `midturn/`. Each turn makes a todo list and runs `./busy.sh 20` per step (a sleep
loop that prints one dot a second); mid-turn `steer one` and then `steer two` are pasted
(bracketed) and sent with Enter, Codex also gets `steer three` with Tab, then `/` is typed
and erased, then (Claude Code) ctrl+b. Other sessions: a subagent (Claude Code), a
streamed answer, a Permission Prompt mid-turn (Claude Code `--permission-mode default`;
Codex `-s read-only -a on-request`, since 0.175 takes only `on-request` or `never`), and
the negative sessions `N` and `M` (Claude Code with `DISABLE_AUTOUPDATER=1`, Codex with
`check_for_update_on_startup=false`): a menu or picker opened while the rows #169 reads
show (the slash menu, the `@` file picker, the model picker; Claude Code with its
background shell footer or its subagent panel, Codex with a Tab-queued message), at all
three sizes, and session `F` (Claude Code): ↓ moves the keyboard onto the subagent panel,
↑ gives it back, then ctrl+r opens the history search. Each
`<agent>-<version>-midturn-<what>-<size>` is its recording's first bytes
up to one cut; each recording's read log is
`midturn/<agent>-<version>-midturn-<session>-<size>.chunks.jsonl` (`{t, b64}` per read,
`{t, in}`, `{t, cut, offset}`), named in the sidecar with the fixture's `offset`.
Sidecars carry the usual fields (`composer` says what the recogniser must read) plus
`recognisedBefore169`: whether it read the composer before the #169 fixes. xshelld's
`tests/submit.rs` types replies into them mid-turn (`mid_turn_real_screens_type_at_once`
and the tests after it), the screens written in 16 KiB pieces as the Daemon reads them.

What Enter does mid-turn, and how each agent draws its queue:

- **Claude Code**: Enter queues. The message shows in the transcript as `❯ steer one` with
  `⎿  Queued · ctrl+x ctrl+s to send now` under it, and the input box goes back to empty
  with the faint placeholder `Press up to edit queued messages` (`-queued-early`, `-queued`,
  `-queued-two`: both messages, one `Queued` line). Claude Code hands the queued messages to
  the model when the running tool call ends (`-taken`: "Got both steer messages"). The
  composer reads empty throughout, so the reply guard has its evidence.
- **Codex**: Enter steers: the message goes into the running turn at once, the input box is
  empty right after (`-queued-early`), and no queue rows show. While a draft is typed the
  hint row says `tab to queue message`; Tab queues instead: `↳ steer three` and
  `shift+← edit last queued message` above a blank row over the box (`-queued-tab`).
- **Pi**: Enter steers too: `Steering: steer one` (one row per message) and
  `↳ Alt+Up to edit all queued messages` above its box, whose top rule carries the spinner
  (`── ⠏ Working ──…`); the messages go to the model at its next step. Pi has no recogniser
  yet (`composer: true`, `recognisedBefore169: false` everywhere).

What kept a composer from being read mid-turn (`recognisedBefore169: false`), and what the
recogniser now reads, each in its recorded shape only:

- Claude Code: its weekly-limit notice left-aligned right above the box (`-usage-notice`:
  `You've used 42% of your weekly limit · resets Jan 11, 9am (UTC) · /usage-credits to
  keep using …`, shown for about 8 s mid-turn), read by its fixed parts with the percentage
  and the reset time the only variable parts, cut no earlier than `resets`, only with
  Claude Code's own footer below and above it a blank row or Claude Code's spinner row
  (`✢ Nucleating… (7s · ↓ 416 tokens · thought for 1s)`; a menu above it is never hidden by
  it), alone on its row, cut only at the row's edge; after ctrl+b the right-aligned
  `command moved to the background`, alone, above the box and the footer parts `1 shell`, `1 monitor` (also `1 shell, 1 monitor`),
  `↓ to manage` (`-bg`, `-bg-footer`, `-bg-monitor`, `-bg-counts`); a subagent: the footer
  part `↓ to manage` and its panel below the footer, read only as recorded (one blank row,
  `● main`, then `◯ <agent>  <task>  <time> · ↓ <n> tokens` rows: `-subagent`,
  `-subagent-after`, `-subagent-unfocus`), and only while the caret shows on the input row:
  with the keyboard on the panel (`-subagent-focus`, `-subagent-focus-agent`: `❯ ● main`,
  the footer `↑/↓ to select`) Claude Code hides it; then `/tasks to see subagents`
  (`-tasks-footer`). The footer is read cut only at the grid's edge and only after the
  permission mode and whole parts: right after a separator (`esc to interrupt ·…`,
  `-footer-cut-50x40`), right after a whole part (`esc to interrupt…`, `-bg-monitor-60x40`)
  or inside one (`· ↓ to ma…`); a cut part alone (`↓ to ma…`, `/tasks…`) may be a picker's.
- Codex 0.175.0: its status row reads the effort `default` (`GPT-6-Luna default ·
  /tmp/slice2/proj · …`), which the recogniser did not list: no Codex 0.175 screen read as
  the composer, idle or busy. At 50 columns the hint row also cuts the warning to
  `⚠ 1 · f2` (`-hint-cut-50x40`), read only as recorded: the last row under the framed
  composer, after Codex's own hints, reaching the grid's edge.

Refused on purpose: at 50 columns `⏵⏵ bypass permissions on · 1 monitor · esc to…`
(`-bg-ambiguous-cut-50x40`, `composer: false`): `esc to` may start a dialog's
`esc to cancel`, so a reply waits until the row changes. The history search (ctrl+r) over
the subagent panel (`-history-search`) is never the composer.

Codex 0.175's `notify` and the Agent Status: Codex runs a side thread a few seconds into a
turn to make the task title, and its `notify` reports that thread's end as
`agent-turn-complete` (`"last-assistant-message": "{\"title\":…}"`, a `thread-id` that
is not the session's). The Daemon used to read it as Finished while the turn still ran
(`• Working … · 1 background terminal`), and the idle rule then returned queued replies
`not-ready`. The hook client now drops a turn end only when its payload is that thread's:
its one input message is Codex's title prompt (`Generate a concise, single-line task title
of at most <n> characters …` then `User prompt:` and the user's prompt) and its answer is a
JSON object holding only `title`. No file is read; anything else is a turn end.

Still to record (slice 9): the same screens on Windows (ConPTY) for Claude Code, Codex, Pi,
Cursor, opencode and Antigravity, and the mid-turn screens of Cursor, opencode and
Antigravity on Linux.

## Codex 0.175's MCP tool approval (`codex-0.175.0-mcp-approval-*`)

Recorded 2026-12-11 on Linux with `record.py` (codex-cli 0.175.0, `-m gpt-6-luna -s read-only
-a on-request`, `TZ=UTC`, 100x30, 60x40, 50x40) with `fake_mcp.py`, a stand-in MCP stdio
server named `xshell` that offers `xshell_send` and answers every call with a fixed text
(`-c mcp_servers.xshell.command="python3" -c mcp_servers.xshell.args=["-I","…/fake_mcp.py"]`).
Codex asks before it calls an MCP tool: a one-field form, `Field 1/1`, the question `Allow
the xshell MCP server to run tool "xshell_send"?`, the call's arguments, four options with a
name and a description in a second column (`1. Allow  Run the tool and continue`, `2. Allow
for this session`, `3. Always allow`, `4. Cancel`; the descriptions wrap on rows of their own
at 60 and 50 columns) and the footer `enter to submit | esc to cancel`. After ↓ the field row
reads `Field 1/1 (1 required unanswered)` (`-down-100x30`). A digit selects its option and
submits the form at once, wherever the focus is (recorded: `1` ran the tool, `2` ran it
without asking again, `4` cancelled the call). The recogniser reads this layout only
(`codex_mcp_approval`): the labels are the option names, the keys their digits; a form of
more fields, another question, other options or another footer gives no buttons.

A tool without arguments (`-noargs-100x30`, synthetic: rebuilt row by row from a screenshot
of the sprint 14 end-to-end run of 2026-12-14, where Codex called the real `xshell_whoami`;
scrubbed) has no argument rows and no blank row: the options follow the question at once.
The recogniser reads that form too; a row between the question and the options without a
blank row stays unanswerable. A PTY recording of it needs one Codex turn (`fake_mcp.py` with
a tool without `properties`).
