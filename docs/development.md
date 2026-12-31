# rmux development notes

How rmux is built and tested, and how each ported module behaves. The user
README is [../README.md](../README.md).

rmux is a Rust port of tmux, targeting drop-in command and terminal behavior on
macOS and Linux. The upstream behavioral pin is **tmux `8f25579c`**, version
`next-3.9` (see `oracle/PIN`). rmux has its own sockets and `RMUX*` environment
namespace; it never connects to a C tmux server.

P1 added typed generational server arenas with deferred lease-based removal and
canonical header enums, flags, and encoded key constants.

The G12 model (`rmux-server::model`) owns generation-bearing session, group,
winlink, window and pane arenas, separate public-id indexes, ordered selection
history, paste buffers and format subscriptions. Model mutations expose owned
events and timer requests; the event loop and client/redraw owners consume them
in P7/P8. Pane parsing preserves synchronous emulator barriers, including
alternate-screen geometry repair, and request replies follow a pane-owned FIFO.
Process launch prepares arguments and environment before fork and changes cwd
only in the child. This deliberately does not preserve the pinned `spawn.c`
parent-cwd change on fork failure: the parent's cwd remains unchanged on every
launch path. The child still tries requested cwd, home and `/`, and sets PWD to
the selected directory. Model tests cover lifecycle/selection ordering, store
semantics, monitor cache identity, resize and alerts, plus pinned C/oracle
comparisons and a real pty command parsed into a pane screen.
Spawned pane, job and pipe children share allocation-free descriptor cleanup:
macOS enumerates open descriptors in fixed stack batches instead of closing
every number below `OPEN_MAX`; Linux uses `close_range`. Both retain the
bounded-descriptor fallback if the native operation fails.
`PaneInputHost` supplies synchronous pipe/control delivery, draw and geometry
repair. `PaneModeDriver` and `PanePromptEngine` delegate to the owning mode and
prompt engines rather than installing parallel engines in the model. Server
`model_event` and `option_monitor_removed` dispatch callbacks run synchronously;
in particular, a window-closed callback may retain the window before its final
release. Hook payloads preserve pane/window transitions and prompt types;
activity updates queue alerts, and option-owner destruction releases scoped
hook monitors. Hook-monitor subscriptions require an installed dispatch callback.
`ModelWithClients` lends live G15 client views to G11 target lookup without
creating a second client arena. `rmux_sys::pty::{LaunchOptions, PreparedLaunch,
LaunchedProcess}` is the owned launch boundary.


The G10 format core (`rmux-server::format`) expands arbitrary byte strings with
the pinned lookup order, lazy callbacks/conditionals, POSIX regex modifiers,
time conversion, ordered model/options/environment loops and styled widths.
Its 214-entry registry computes model and emulator facts directly; borrowed
`FormatExternal` facts supply client, mouse, mode, default-colour and pipe data
owned by later phases. Owner and evaluated clients remain distinct, including
job namespaces and legacy layout selection. `ServerFormatRuntime` connects
real job transports and client leases; the model-only runtime emits owned
actions rather than claiming an unstarted child exists. Cached jobs reject
stale callbacks and preserve the pinned update/completion line distinction;
animation uses one generation-checked 100-ms owner timer. G11 argument,
configuration-condition and hook expansion use this same engine.
Mouse word, line and hyperlink formats use copy/view-mode content while those
modes are active rather than the live pane grid.
Format tests include a private-socket pinned-oracle corpus and extracted-C
registry, quoting and time comparisons. Full command-driven regression tests
remain dependent on the P7 server and later client/redraw/mode consumers.

G10 helpers provide restricted byte-preserving JSON, duplicate-preserving model
sorting, POSIX substitution, scored fuzzy masks and eight-section styled drawing.
Drawing comparisons include cells, colours, attributes, links, ranges and cursor
restoration, not just visible text. JSON/substitution tests compile extracted C
automatically; full drawing/fuzzy/sort references can be rebuilt with:

```sh
python3 scripts/build-format-drivers.py --tmux-source /Users/j/fun/tmux --output /tmp/swarm-rmux-build/g10-reference
export RMUX_G10_HELPER_DRIVER=/tmp/swarm-rmux-build/g10-reference/helper-driver
export RMUX_FORMAT_HELPER_DRIVER=/tmp/swarm-rmux-build/g10-reference/helper-driver
export RMUX_G10_SORT_DRIVER=/tmp/swarm-rmux-build/g10-reference/sort-driver
cargo test -p rmux-server pinned_
```

The full reference build needs the oracle's compiler, autotools, libevent,
ncurses and (on macOS) utf8proc dependencies. Missing references report a clear
skip; supplied references must match. Existing configured oracle objects can
also be linked with `scripts/build-format-helper-driver.sh BUILD_DIR OUTPUT`.
Run `TMUX_SRC=/Users/j/fun/tmux cargo test -p rmux-server --test format_json_regsub`
for automatic JSON/substitution C extraction; `RMUX_JSON_REGSUB_DRIVER` selects
an already compiled driver for the parser, typed accessor and substitution corpus.

The G16 control transport (`rmux-server::control`) keeps LF command framing,
typed command guards, deferred notification FIFO, independent pane OFF/PAUSED
flags, and two retained consumer offsets. Its reply-barrier chain and per-pane
chains share generation-bearing block slots; raw bytes remain in the model pane
buffer and are octal-encoded only when serviced. Control notification sinks are
registered before hooks. Subscription timers use the model monitor engine.
Regular identified input/output descriptors use bounded direct I/O scheduled on
the server loop, rather than mio registration; pipe/socket/tty endpoints retain
normal readiness ownership. The differential also attaches to an existing
session with regular-file stdout to cover that startup path.
Run `cargo test -p rmux-server --test control_oracle` for the private-socket
command-stream differential. It builds rmux in the running test's Cargo target
directory; `RMUX_CONTROL_BINARY` explicitly selects another binary.
Only guard timestamps and command sequence numbers are normalized; protocol
bytes and notification ordering remain exact.

The G20 command handlers connect session/window creation, pane break/join/move,
pane capture, prompts, menus and modal popups to the model and UI owners. Initial session dimensions
are passed explicitly to window spawning; repeated environment overrides apply
after client environment updates. Prompt cancellation and failed asynchronous
conditions release prepared command state and resume waiting queue items.
Multi-input prompts update the in-flight engine before accepting the next
answer, preserving independent indexed template values and input prefills.
Selecting a pane with `attach-session` invalidates the target and former active
pane contents when their active/inactive styles differ, before switching panes;
unchanged styles and unrelated pane contents do not need a redraw.
Run the private-socket G20 creation/capture/pane-transfer comparison with
`RMUX_COMMANDS_A_BINARY=target/debug/rmux cargo test -p rmux-server --test commands_a_oracle`.

G06 SIXEL support is off by default; build `rmux` with `--features sixel`.
The server owns one image registry, including saved alternate-screen images,
with the pinned nineteen-image global FIFO limit. Pane screens explicitly bind
image owners; text-only status, menu and format screens remain image-free.
The codec preserves sparse rows, exact compression and full cached fallback
bytes for clients without SIXEL or known pixel metrics. `#{sixel_support}` and
graphics replies report the compile-time feature, not outer-client capability.
Direct pinned C tests compare codec state, registry orders and screen hooks;
`images_oracle` compares graphics replies and outer-terminal image/control bytes
using `RMUX_BIN` and a separate `RMUX_SIXEL_ORACLE` built with `--enable-sixel`.
The ordinary `oracle/bin/tmux` stays feature-disabled. Bounded randomized codec
pipelines supplement these exact-byte comparisons.

Linux `--features systemd` enables socket activation without libsystemd.
The process-start boundary harvests inherited descriptors exactly once before
other descriptor opens, clears activation environment variables, and passes an
owned listener into the `-D` foreground server. It adopts the listener's actual
pathname without unlinking or rebinding. Normal daemon startup drops activation
and binds normally, matching the pin's changed-PID behavior after fork.
Activation has no effect on macOS.

G18 copy/view modes (`rmux-server::modes::copy`) own snapshot or parser-backed
history, absolute selection anchors and a separate visible screen. Snapshot
refresh reconciles monotonic scroll counters in place and falls back to cloning
only for changed geometry, generation or invalid balance. Character/word/line
and rectangular extraction preserve tmux's vi/emacs endpoints, raw UTF-8 bytes,
tabs, ACS translation, soft wraps and final-newline rules. Search uses libc
POSIX regex, byte smart-case and viewport generation marks with row-level
200-ms/10-s deadlines. Styles, line-number gutters, position indicators, marks,
selection and lazy cursor/search formats share the existing format/UI engines.
Refresh, drag and command-view parser recovery timers resolve exact ModeIds;
mode teardown cancels registrations and releases both screens and hyperlink
leases. Run `cargo test -p rmux-server modes::copy`; pinned-C differentials
include failure switches `RMUX_COPY_SNAPSHOT_MUTATE`, `RMUX_COPY_RENDER_MUTATE`
and `RMUX_COPY_SEARCH_MUTATE` (setting any switch must fail its comparison).
The CLI differentials `copy_core_oracle` and `copy_commands_oracle` require a
built binary (`RMUX_COPY_BINARY`) and the pinned oracle (`RMUX_ORACLE`). Core
cases compare parsed PTY cells/styles/cursor and exact clipboard payload/order,
not renderer packetization. Command cases use two private key-mode lanes,
retaining all 99 commands in both modes and distributing prefixes 1, 2 and 5.
The ignored `exhaustive_copy_commands_modes_prefixes_match_pinned_oracle` test
runs every command/mode/prefix combination on demand with `--ignored`.
Generic argument errors and read-only checks share representative dispatch probes.

## Build

Stable Rust 1.85 or newer (edition 2024):

```sh
cargo build --workspace
cargo run -p rmux -- -V
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace       # fast default run
cargo nextest run --workspace -P full
cargo test --workspace --doc
```

Before publishing changes, run the formatting and full-workspace Clippy gates
above as well as the tests. CI (`.github/workflows/ci.yml`, about 7 minutes)
uses the current stable toolchain on Linux and macOS; a passing targeted test
does not cover formatting or new stable lints. The full upstream regress suite
is in `.github/workflows/oracle.yml`: weekly, by hand, and on changes to
`harness/`, `scripts/build-oracle.sh` or the workflow. It runs all 201 scripts
against the oracle, then against rmux with `--rmux`, using that runner's oracle
run as the baseline. Expect about an hour.

Tests run under [cargo-nextest](https://nexte.st) (`brew install cargo-nextest`),
configured in `.config/nextest.toml`. The default profile skips the copy-mode
oracle grids (`copy_core_oracle`, `copy_commands_oracle`) and three oracle
matrices of 90 s or more each (two in `g19_modes_rest`, plus
`client_screen_matches_oracle`). It runs pty oracle tests at most two at a time
and kills a test that runs longer than 3 minutes. The
`full` profile runs every test with a 20-minute limit per test. Plain
`cargo test --workspace` still works but runs the test binaries one after
another with no hang limit.

Most oracle tests drive the rmux binary at `$CARGO_TARGET_DIR/debug/rmux` (or
`target/debug/rmux`) as it is; a test run does not rebuild it, because it is
another package's binary. Run `cargo build -p rmux` first, or the tests compare
the oracle against an old build.

Only `rmux-sys` permits unsafe code. Workspace clippy warnings are errors.

The re-executed server installs its own handled signal dispositions and unblocks
signals only after its wake descriptor is registered. A client's inherited blocked
or ignored `SIGTERM` cannot leave an idle server immune to shutdown; the CLI
regression exercises that process boundary in an isolated child.

The G00 header-value test extracts `8f25579c` into a temporary directory and
compiles a C reference to compare all enum, key, flag and composite-mask values.
Set `RMUX_TMUX_SOURCE` to the pinned tmux git checkout (default:
`/Users/j/fun/tmux`). The test reports a skip when the checkout or C compiler
is unavailable; libevent headers are required when the reference is present.

The G01 foundation tests (`rmux-util`, `rmux-sys`) compile small C programs
from the pinned `utf8.c`, `utf8-combined.c` and `compat/*.c` (`TMUX_SRC`,
default `$HOME/fun/tmux`) and compare decoder widths for every code point,
vis/unvis, strtonum and base64 against them; the width programs link the same
Homebrew `libutf8proc` the oracle uses (`pkg-config libutf8proc`). On macOS
`rmux-sys` links `libutf8proc` for `utf8proc_charwidth`; Linux uses libc
`wcwidth`. One test drives `oracle/bin/tmux` with `#{w:...}`. Missing
prerequisites print a skip; a failing C compile is a test failure.

The G03 grid tests (`rmux-emu/tests/grid*.rs`) drive a C driver built from the
pinned `grid.c`, `grid-view.c` and `grid-reader.c` (`tests/grid_reference.c`)
with scripted and randomized operation sequences and compare the full grid
dump, `grid_string_cells` output and reader cursors line by line. The oracle
replay feeds `regress/copy-mode-test.txt` to `oracle/bin/tmux` on a private
socket and compares the copy-mode cursor after each word motion.
Set membership stops at the C-string NUL boundary and decodes separators without
per-motion heap allocation. First-column padding, empty grids with history and
resize allocation tails have pinned-behavior regressions; reflow and unwrap
use logical row counts, not spare line storage. P2 accepts the in-process million-
operation grid invariant test; standalone cargo-fuzz targets remain P11 hardening.
The G05 parser owns the end-to-end byte-stream/capture comparison.

The G04 screen port adds lifecycle, selection, resizing and alternate state,
screen writing, reusable row collection, Unicode combination, borders and
preview helpers. `screen::write::TtySink` receives borrowed screen state with
pre-mutation draw snapshots; `ScreenOnlySink` supports emulator-only execution.
Recording-sink tests exercise drawing without a terminal implementation. The
screen C reference compiles pinned `screen.c` and `screen-write.c` in a temporary
directory and compares scripted and randomized operation-boundary grid dumps.
Image integration remains P10; server-owned timers, sync replay and alternate
layout repair stay at the adapter boundary rather than importing server types.

The G05 port (`rmux-emu/src/input/`) is the `input.c` state machine and the
`input-keys.c` key encoder. `InputCtx::parse_step` runs the parser until the
next server-visible point (reply, request, title, bell, OSC 133 event, sync or
alternate switch, ground-timer change) and returns it as an `InputEffect`
borrowing only parser scratch; handlers resume mid-sequence (private mode
lists, WINOPS, OSC 4 pairs, OSC 10/11 style-then-redraw, OSC 133 D
event-then-marker). `InputCtx::parse` drives the steps with a synchronous
`InputSink`. Server glue (pane flags, request FIFOs, timers, `input_key_pane`)
lands with G12/G15; the sixel decode waits for G06. `input::dump` reproduces
`capture-pane -p -e -N -S -`, `-F` and the cursor/mode format line byte for
byte; `tests/input_oracle.rs` feeds 71 streams covering every sequence family
to `oracle/bin/tmux` (`cat` in an 80x24 pane) and to the emulator and requires
exact dumps (three extra byte-split runs compare used cells because storage
rounding depends on writer boundaries). `tests/input_random.rs` runs 2000 random streams for panics,
invariants and whole-versus-split agreement, and `tests/input_parser.rs` and
`tests/input_keys.rs` hold the spec unit cases. `send-keys -R` reads the current
`extended-keys` option on each reset: `always` restores mode 1, including extended
Ctrl-Tab and Ctrl-Shift-Tab sequences; `on` and `off` restore standard mode.

The G07 outer-terminal port (`rmux-tty`) replaces the ncurses runtime with a
compiled terminfo reader and typed parameter interpreter, then applies the pinned
capability overrides, feature table and ACS mappings. `Tty` owns buffered terminal
output, cursor and attributes, lifecycle, flow-control effects and timer requests;
the server must drain effects after each call, synchronously refresh `TtyOptions`
before the next command or hook, and synchronize UTF-8/theme changes through
`TtyHostInfo`. Capability-expanding operations borrow the server's single
`TparmState`, preserving uppercase variables across terminals. `draw_line` also
borrows the shared `HyperlinkRegistry` so its default style can resolve screen
links. G17 maps G04 draw snapshots to per-client `TtyCtx` and applies returned
redraw requests before the next draw; no server lookup lives in `rmux-tty`.
The terminfo tests compile a capability/parameter helper against the oracle's
Homebrew ncurses 6.6 and compare raw capabilities and `infocmp`; tty byte tests
compile pinned C output routines and capture their output buffers. Missing
reference prerequisites report a skip; an available reference must run.
The selected macOS ncurses build supports directory and inline databases, not
hashed databases. Optional sixel output remains with G06/P10.

The G08 port (`rmux-tty/src/keys/`, `rmux-tty/src/key_string.rs`) decodes bytes
from the outer terminal and parses or prints key names. `TtyKeyDecoder` owns
the ternary key tree (xterm templates, raw table, terminfo `k*` capabilities,
then `user-keys` in index order; a later insertion replaces the node an earlier
lookup stops at, as in C; capability and user strings stop at their first NUL,
and an empty user string is inert instead of reading past its terminator), the
bracket-paste flag, the last mouse position and the
escape-timer phase. `next` borrows the unread input and returns one
`DecodeStep`: a key or mouse event with its raw bytes, or a typed terminal reply
(OSC 52 clipboard, OSC 4 palette, OSC 10/11 colours, primary/secondary/extended
DA, DECRPM sync, window size), plus the timer request and theme notification the
server must apply before the next step. Input forms are the C ones: legacy
`ESC [ M` and SGR mouse reports, `ESC [ 27 ; m ; k ~` and `ESC [ k ; m u`
extended keys, and the Meta/NUL/VERASE/C0 byte fallback. `parse_key_name` and
`write_key_name` keep the C quirks (lowercase `0x` only, `^x`, case-sensitive
`User%u`, NUL-terminated 64-byte caller output, `Invalid#` for unprintable values).
Closing a decoder releases its tree storage. The G01 UTF-8 registry is
thread-local, so neither API takes a context argument.
`tests/keys_cref.rs` drives the pinned `tty-keys.c`/`key-string.c` through
`tests/keys_reference.c` with the same scripts (tables, splits at every byte
with and without expiry, replies, timers, 1500 random sequences, names);
`tests/keys.rs` holds the tree, timer, `regress/tty-keys.sh` and oracle
`list-keys` round-trip checks.

The G09 option table and environment store (`rmux-server::options`) retain all
269 pinned entries and seven aliases. Native builds probe ncurses `setupterm`
for `screen-256color`, `tmux`, then `tmux-256color`, matching `configure.ac`;
cross builds default to `screen`. Set `RMUX_DEFAULT_TERM` at build time to match
an oracle configured with `--with-TERM`. Linux selects `vlock` when present in
the build PATH, otherwise `lock -np`; `RMUX_LOCK_COMMAND` explicitly overrides
that configured default. Mouse defaults to on on both platforms, as in
`Makefile.am`. The `systemd` feature clears activation variables in child
environments. Generated pane identity uses `RMUX` and `RMUX_PANE`. The P12 TSP
broker starts enabled; `RMUX_TSP_BROKER=0` in the server process disables it
for that process, and there is no live option to change it afterward. An
explicit `refresh-client` still re-probes. A client with the rmux-only client
flag `no-tsp` (`attach-session -f`, `new-session -f`, `refresh-client -f`) is
never probed and reports `client_tsp` `no`; setting the flag closes its
projections, and clearing it probes again. Pane programs
receive `TERM_PROGRAM=rmux`, the actual rmux package version in
`TERM_PROGRAM_VERSION`, and `RMUX_TSP=1` only while the broker is enabled at
spawn; configured `TERM` is preserved. While the broker is enabled, a pane
without its own `PI_TUI_NATIVE` gets `PI_TUI_NATIVE=1`: released omp skips its
TSP probe under a tmux `TERM` unless that override asks for it, and an explicit
`PI_TUI_NATIVE=0` still wins. Read-only formats
`client_tsp` (`unknown`, `no`, `v1`), `pane_tsp` (`ansi`, `switching`, `native`,
`detached`), and `pane_tsp_epoch` report broker state, not terminal-environment
guesses. `pane_tsp_view` reports the desired renderer independently of the app's
chosen renderer: `native`, `ansi`, `detached` (no physical viewers), or `pending`
(a visible client's TSP probe is unresolved). The probe waits 1 s for the
client's DA1; a DA1 without a hello is final (`no`, no retries), while no DA1 at
all marks the client `no` meanwhile and keeps the probe open: a late answer
still counts, and the probe is sent again after 1/3/10 s and once on the
client's next key or resize, with no `pending` view in between. Answers are
matched to probes in order, so a client that catches up on a backlog settles on
its answer to the newest probe. Control observers do not count as
viewers. Changes expose an ordered `OptionsChange` plan for the G14 host;
monitor removal releases values before monitor cleanup and option unlink.
TSP replay holds one immutable revision across tty queue-full retries; subsequent
frames and latest palette/sheet updates stay pending until that revision is
admitted. Source-op coverage becomes visible only at frame admission, and blob
base64/APC bodies are generated as the tty drains rather than eagerly buffered.

The rmux-specific `rmux-reprobe`/epoch/`rmux-ready` contract selects one renderer
for a pane, chosen by the viewer in use: the writable viewer with the newest
input. If that viewer can show the native view, every eligible TSP viewer gets
the projection, and an idle viewer that cannot (a plain or read-only plain
attachment, or one smaller than the window) sees the cell note instead. If it
cannot, all viewers get ANSI. A client on another window does not count. Native
rendering requires at least one eligible TSP viewer and a sole visible or zoomed
pane, without cropping, panning, floating panes, popups, pane modes, or menus.
Client command prompts and messages remain native when the viewer supports the
dock/status kinds (prompts also require `input`); other overlays retain the cell
fallback. The
outer surface hides cell status, borders, titles, and scrollbars without
changing saved options or layout. A native viewer gets the shown pane's reported
directory even with `set-titles` off. If terminfo lacks the path capabilities,
rmux writes OSC 7 directly. The native status strip includes the active
prompt/message; prefix keys remain rmux input. It follows the program's last
dock row except on an inline `omp.session` in Tern with `styles` and `el`:
there it is pinned to the bottom of the pane's `layer`, beneath the program's
overlays. Inert row boxes in the `dock` reserve its height without lifting
the strip when Tern seats the composer over the welcome card. rs-ttyd keeps
the real bar in its dock. With `styles` and `el`,
the strip projects color/attribute runs from the same rendered status grid as
the tty, retaining inline styles and highlighted padding. Tern collapses white
space by the segment's `white-space`, so the sheet sets `pre` on segments, not
runs. Each window segment owns the `window-status-separator` drawn after it,
so window spacing matches the tty and a dropped window drops its separator.
On a narrow strip the window list gives way first, as on the tty: other
windows drop before status-right, status-left and the current window.
With `mouse` on, every segment drawn from a status range takes a `click`
action; rmux replays it as a tty press and release on that range, so the same
status mouse bindings run (`MouseDown1Status` and friends, `=` naming the
clicked window). With `mouse` off the strip is inert.
Default backgrounds remain transparent; default foregrounds and ANSI 0–15
colors use Tern's terminal variables rather than the app palette. Other colors
are fixed, so the sheet does what Tern's grid does under its default
`contrast` setting: `light-dark()` gives light themes the color relit just to
WCAG AA against its background (the reported light background or white
behind default backgrounds) and dark themes the original. Theme-variable colors
and text on the terminal's foreground (reverse over a default foreground) are
not relit, and the relit hue can differ from the grid's. The broker-owned sheet
is sent before the matching frame and replaced when styles change, including
after a blocked send. Without those capabilities, text and fitting remain
host-styled.
Opening an inline or ordinary screen projection clears cell mouse reporting
before the surface open, letting Tern scroll locally without a resize. Cell UI
restores its own mouse modes; stray native wheel reports do not enter copy mode.

When every native viewer offers `flow` and `styles` and has the status line
at the bottom or off, rmux offers `rmux-overlay`. A program can then open a
`screen` surface with `role:"rmux.overlay"` to put a page over the live mouse
grid. Without the offer this is an ordinary screen surface. With it, rmux
leaves the outer alternate screen, scrolls the old main screen into history,
and opens a `flow` surface at row one, column one. The program sizes its page
to the pane rows from the top; rmux puts the native strip at the bottom of
`layer`, without reserving any dock space. A covered inline document survives
in the pane and is replayed on return: the host cannot keep its inline open
and give the grid the mouse at the same time.

While this overlay is shown the outer tty follows the program's tracking
(1000, 1002 or 1003), with SGR (1006) and optional pixel coordinates (1016).
Mouse reports over the pane go to the program without running pane bindings
or entering copy mode. Coordinates stay in the original cells or device
pixels, including Tern's zeroes; the pane pty uses the active viewer's pixel
size per cell. The status strip still uses its own click actions. Closing,
switching away or detaching drops the anchor and turns tracking off.
Surface visibility is reported to the program, not used as projection eligibility:
an offscreen surface stays open so its next visible event can still be routed.
For broker-aware programs, UI entry first requests a complete ANSI paint;
leaving the ineligible view can return the same live program to a fresh native document.
This is not simultaneous native/ANSI rendering or a TSP-to-cells converter.

A program whose `hello` lacks the broker feature (any TSP program, released omp
included) is a stock program: it negotiates once and cannot be asked to switch.
It gets a real `hello` reply only when it starts with only eligible TSP viewers,
and then stays native until it exits or sends its next `hello`; otherwise it
gets no reply and paints ANSI rows. A native stock program survives detach and
reattach (the retained document replays) and new TSP viewers. While a plain
viewer is attached or the pane is otherwise ineligible, viewers see the plain
grid, which a native program does not paint; keys still reach the program, and
native rendering resumes once the pane is eligible again. rmux acknowledges a
stock program's frames itself whenever no viewer draws them.
Stock programs enter cell modes and menus immediately on the existing grid,
without waiting for an ANSI repaint they cannot provide. Leaving the cell UI
replays the retained native document; copy-mode commands never block later
prefix keys such as detach.
OSC 133 prompt zones do not end a registered reader while its captured process
group still owns the pane PTY. omp's text user-message renderer emits these
zones too; treating them as a shell handoff erased the hello and prevented
split-to-native recovery. Actual foreground-group changes still retire the
reader, and prompt markers without an identifiable live group keep the existing
teardown behavior. Regression coverage uses a real PTY foreground program;
real-omp prefix split/kill recovery preserves the PID/draft and epoch after
the same prompt-zone sequence.
Native prompts use generation-bound `rmux:prompt:*` input nodes and the existing
tmux prompt engine. UTF-16 edit events validate pre-edit length and scalar
boundaries, map the raw host cursor through C0/DEL sanitization, and resynchronize
rejected edits. Stale IDs and app edits while the client prompt owns input are
ignored. Host send uses normal Enter continuation; native undo keeps at most
100 edits and raw text mutation resets it. Vi command mode and empty
backspace-exit prompts are readonly so their keys use rmux's existing command
engine. Messages retain readonly prompt focus; dock updates keep the input node
in place without moving it, including multi-line status bars.
Program hellos are forwarded unchanged: no feature is injected into generic
apps, and prompts use raw keys when the program did not request host editing.
Cancel/submit restore the canonical application focus without changing
its document. Stock-native column-only changes update the contract and resize
event in place; capability/limit changes still replace the projection.
Exact outgoing app `hello` is cached per tty generation so retained-pane
projection replacements skip redundant queries/DA1. Each replacement still
closes/opens and replays the retained document. A window switch is not a
replacement on rs-ttyd: when the client leaves a window whose pane projects an
open inline surface, the projection moves to the client's hidden set
(`ClientTspState::hidden`, LRU order, front = least recently hidden) instead
of closing. How many it holds comes from the viewer's hello reply at detection
(`ClientTspState::hidden_cap`): `suspend: N` with N > 1 is many mode, cap
`min(N, RMUX_HIDDEN_MAX)` (8); `"term":"rsttyd"` without it is legacy mode,
cap 1, the single slot rs-ttyd 1.10 and older keep; every other host (Tern,
an unknown `term`) has cap 0 and closes on the switch (`x`, `keep:false`),
reopening with a replay on the return, as a replacement does: Tern 0.8.4
keeps a live suspended inline surface's `dock` strip over the last grid row
(rmux's status line), over the alternate screen too, and program sheets cannot
reach the region elements, so only `x` gives the full grid back. The host gets
a frame that starts with `["suspend"]` and keeps the surface (rs-ttyd parks
it, DOM unmounted, and gives the whole pane to the grid), the cells go back to
the alternate screen and the grid redraws in full. While hidden the projection
is silent: the program's frames and metadata queue on it, the host's acks
still pay the projection's own credits, a hidden projection is never "drawn"
(stock programs keep getting their credits from `release_undrawn`), and the
queue coalesces per node (`Projection::admit` in `tsp/projection.rs`): the host
applies a whole frame before it draws, so a later `set` of a node merges into
its pending `set` (shallow, null removes, newest wins) and the merged op takes
the newest position; `text append`s concatenate the same way and a `text
replace` drops the node's pending text ops; `settle`, `reveal` and `focus` are
last-write-wins; a `del` drops the pending ops of the removed subtree and
cancels a pending `add` of the node when nothing between them could tell
(`cancel_add`: no anchor beside it, no `focus` into it, no `move`, no other
`del`), leaving an empty `set` of the parent in the `del`'s place for the
unsettle of the parent chain the pair did; a `move` seals its subtree's
pending ops and a text op seals a `set`
of `text` (and the reverse), because those read each other. So a busy omp
(agent rows deleted and added again, `age` clocks re-set several times a
second) resumes with one op per changed node, whatever the time away, and the
`PENDING_OP_LIMIT`/`PENDING_BYTE_LIMIT` reconcile that bounds the coalesced
queue only sends a long-hidden projection a replay into the open surface (no
`o`, same id) when many distinct nodes changed. Coming back to a window whose
pane has a hidden projection leaves
the alternate screen and sends one frame starting with `["resume"]` followed
by the queued diffs and the refreshed bar; in many mode the projection the
client was looking at hides first (`["suspend"]`), so an omp-to-omp switch
between recently seen windows is two frames and no replay. A pane another
client keeps viewing stays `Native` and the leaving client's projection still
hides, as long as the stock contract does not change with the viewers: a
host whose features differ (Tern has `reduce-motion`, rs-ttyd does not)
changes it, and the pane's projections close as before. A suspend that waits
for credit when the client leaves closes instead, because a host that parks
several surfaces ends an unsuspended one on the next `o` without a word. The
set holds inline projections only (a screen page, a covered pair or an open
still waiting for its blobs closes as before, leaving the parked entries) and
never two entries of one pane. Over the cap the least recently hidden entry
closes with its own `x` (eviction, never the entry of the window the client
is going to); the host over its own cap sends `gone` for a parked surface
and rmux just drops that entry. An `x` for an entry while another projection
of the client survives is a bare `x` queued behind the surviving frames; only
a close that leaves nothing drops the unsent queue. An entry also closes with
`x` when its pane selects another surface (legacy mode closes every hidden
entry before another `o`, because a single-slot host ends the parked surface
silently), when the
pane's contract changes or its program leaves (only that pane's entries), on
a host `error` for it, and on teardown (one `x` per entry); re-detection drops
them all.
A replay carries every blob its document references that the host is not known
to hold, so an omp↔omp window switch used to resend megabytes of images the
page already had. A host whose `hello` reply lists the `blobstore` feature
promises that its answer to `q blobs` covers the whole terminal, across
surfaces and projection close/open (Tern and rs-ttyd 1.4.0 send `blobs` but not
`blobstore`; for them nothing below happens). Opening a projection for such a
host (`tsp/project.rs::open_projection`) asks
`{"q":"blobs","ids":[...]}` with every verified blob the surface's document
references, lowercase, cut to fit one APC of the host's `apc`, in the same
DA1-fenced transaction and `Replay` request as the program `hello` (the
request is created for the query alone when the hello is unchanged). Every
open asks again: a reloaded page has an empty store, and a `gone` for any of
the client's projections clears `confirmed_blobs` (the host may have lost its
store with the surface). Until that request's DA1 returns, or 1 s passes
(`client_runtime.rs::time_blob_wait`), the new projection sends nothing
(`Projection::awaiting_blobs`) but already counts as native
(`Projection::is_open_or_opening`), so the cell grid does not paint in
between; then the replay goes out without the blobs the host's `have`
listed. The answer replaces what the client is known to hold for the asked
ids (`accept_blobs`); on the timeout the request expires and the asked ids are
dropped from `confirmed_blobs`, so the replay sends every blob as before; a
timeout only ever drops ids, which can only cause a resend. A late answer for
a replaced or closed projection is ignored (pane + projection generation).
Closing a projection that still waits sends no `x` (the host never saw its
`o`) and cancels its timer; its request still ends at its DA1. A blob that
arrives while the projection waits rides the replay.
A broker-aware program's frame is acked when the viewer in use has drawn it
(`tsp/client_runtime.rs::release_surface`). The viewer in use is the writable
native viewer with the newest input, ties going to the lowest client id: the
same client that leads presentation (`cell`, `dark`), picked by
`tsp/contract.rs::viewer_in_use`. Other viewers don't gate the ack. A viewer
out of credit (rsttyd offers 2, and the status bar spends one whenever it
changes) holds the coalesced pending ops until its next ack; only the
`PENDING_OP_LIMIT`/`PENDING_BYTE_LIMIT` reconcile turns a slow or stalled
viewer's projection into a snapshot that it catches up on with a replay. Until
v0.6.2 any frame without credit did that, so fast typing next to a ticking
`%H:%M:%S` bar resent the whole document (over 1 MB on a long omp session) a
few times a second. With no native viewer there is no ack. Until 2026-10-21
the ack waited for every viewer, so one slow client (a background phone tab)
paced omp for everyone and `attach-session -d` was the workaround.
Replay serialization reads canonical nodes/properties directly rather than
allocating a temporary JSON document. One topology pass prepares routing and
error coverage; root properties, child/settled order, focus/suspension, and all
five elapsed-age paths retain their semantics. Blob discovery and the client
send path borrow retained state instead of cloning properties, confirmed blob
sets, and open metadata on each tick. Chunk buffers reserve their final payload
capacity only when the tty drains them; queued replay revisions remain immutable.

A release preparation benchmark with 4,100 retained nodes dropped from 6.9 to
2.6 ms and about 23.4 to 6.1 MB of allocated bytes; 16,388 nodes dropped from
52.2 to 23.4 ms and 93.5 to 24.3 MB. Encoded frame sizes were unchanged. Matched
real-omp PTY switch smoke for a small document stayed about 1.7 ms to first
frame before/after: these optimizations target large replay preparation, not
Tern rendering time or reduced wire payload. Native rename, split/zoom, and
500 rapid resizes retained the app/draft without protocol errors.
Live frames (keystrokes, streamed tokens) cost O(change), not O(retained
document): each document maintains its retention size estimate and blob
reference counts as nodes change, and a live projection applies its topology
changes in place (only a replay installs a fresh topology at commit) with a
running count of rmux prompt ids. Before this, every frame re-serialized all
node properties and walked every node, and every live send cloned the whole
outer topology, so long omp transcripts made typing lag. With a fake native
terminal acking immediately, server time per keystroke frame went from 0.5,
2.1, 13.5, and 32 ms at 1.5k, 6k, 24k, and 48k retained nodes to about 5 µs at
every size. A `del` still scans the outer topology once per projection. At
`-v`, each frame logs `tsp …: frame <sf> s=… ops=…: <nodes> nodes, <bytes>
bytes, <µs>us`.
A screen surface the program opens over its open inline surface (omp's rewind
page) becomes an outer screen surface over the client's still-open outer inline
surface, on the main screen, as Tern does for
a program in its own pane. Closing it only sends its `x`: the host shows the
inline surface again and the next frames are live diffs, with no replay. Frames
for the covered surface still queue on its projection, the host's acks for it
still pay the program's credits, and a `gone` or `error` on it rebuilds both
projections. Teardown closes the screen surface, then the inline one with the
grid restore. Another screen replacing the page keeps the covered inline.
The broker runs on every loop turn, so its hot checks do not allocate: the
display contract keeps kinds and features as bitsets (`tsp/wire.rs::NameSet`,
one bit per name in a server-wide table of the names viewers have offered),
borrows viewer hellos, and `project_pending` asks whether a contract exists
without building one. Frames apply without cloning their ops.
The broker passes through what it does not need to understand. A program is
offered the kinds and features every viewer of its pane offers, whatever their
names, less `WITHHELD_FEATURES`: features that stand for a protocol part the
broker would have to implement itself. General `flow` output among live grid
rows is not supported; `rmux-overlay` is negotiated by rmux, never passed
through. A node's kind is checked against the pane's contract only, `text` and
`splice` edit the `text` of any node, and a viewer event of any name on the
shown surface goes to the program, except from a read-only client, for a node
the document lacks, `edit`/`undo`/`send` the program's hello does not list,
and the names the broker itself sends (`theme`, `motion`, `features`,
`rmux-*`). A `checkout` event without `sf` refers to the shown surface.
An `error` about a program's sheet (`sheet`) or node (`id`) goes to the program
and changes nothing else: the host skipped that part and still draws the
surface.
Names come from a terminal: one that is empty or over 64 bytes is
ignored, as is a new one once the table holds 256.
A macOS pty moves at most 1 KiB per read or write, so a pane read drains what is
there (up to 64 KiB) in one turn, and the tty keeps writing protocol bytes while
the host drains them (up to 64 KiB per turn). Measured in headless Tern 0.8.4 on
mbp (2026-10-20) with real omp on a 300-turn synthetic session, first rewind
frame acked after `o`: 165 ms before, about 70 ms after (omp direct in Tern:
about 45 ms); back to the transcript: 125 ms before, about 17 ms after (direct:
about 17 ms). The 656 KB page write from omp into the pane pty takes about the
same time as it does into Tern's pty, and the rest is the broker's frame apply.
Native tty teardown closes the outer surface and restores terminal modes before
a final owned DA1 barrier. rmux keeps raw input active to consume delayed TSP
replies and delays `MSG_EXITED` until the barrier completes. If the terminal
does not answer, a one-second timeout after output drains releases the tty;
pending replies are drained before restoring the shell's termios.

`crates/rmux/omp/{package.json,rmux.ts}` is embedded in the executable;
`rmux omp-plugin DIRECTORY` is the low-level export of the managed
`rmux-terminal` package, which `rmux update` runs from the new binary to compare
bundles; without a directory it prints the standalone extension. Cargo packages
include both files. Do not also load a loose copy of the extension.

The user-facing commands default to `$HOME/.omp/local-plugins/rmux-terminal`
(`--dir PATH` overrides; no HOME and no `--dir` is an error) and spawn `omp`
from `PATH`:

- `rmux install-plugin` writes `package.json` and `rmux.ts` into the directory,
  overwriting what is there, then runs `omp plugin install DIR`, which symlinks
  `~/.omp/plugins/node_modules/rmux-terminal` to it so it appears in
  `/plugins`. Without omp on `PATH` it exits 1 and prints the command to run.
- `rmux update-plugin` exits 1 if `DIR/package.json` is missing or is not the
  `rmux-terminal` package (it never creates the directory or overwrites a
  foreign package) and exits 0 without calling omp when both files already
  match the bundle. Otherwise it rewrites both files and re-runs
  `omp plugin install DIR`: omp records the version in
  `~/.omp/plugins/omp-plugins.lock.json`, and `omp plugin upgrade` refuses
  linked local plugins. If omp is missing it only warns and still exits 0, since
  the symlink already serves the new files. `--check` writes nothing and exits
  10 when the bundle differs.
- `rmux uninstall-plugin` runs `omp plugin uninstall rmux-terminal` when
  `omp plugin list --json` lists it, then deletes `rmux.ts`, then
  `package.json`, then the directory if empty. A missing directory is fine. A
  present directory without a `package.json` naming `rmux-terminal` is an
  error (exit 1): omp is not called and nothing is touched. If DIR is a
  symlink, only the two files inside the target are removed; the link and the
  target directory stay.

omp failures exit 1 with omp's output and status on stderr.

Through omp 19.1 the extension uses omp's public widget factory to obtain the
live TUI and stops/starts only that UI to repeat
the stock program's `hello`, never restarting the agent or changing sessions.
A read-only `rmux -C` observer with `no-output,ignore-size` subscribes to
`pane_tsp_view`. Those subscriptions are reevaluated immediately after broker
recomputation; unrelated monitor formats keep their normal periodic cadence.
The plugin coalesces subscription changes and TUI starts into a managed one-shot
reconciliation. It ignores detached/pending desired views, settles native-to-ANSI
changes for 150 ms, and waits for negotiation/editor ownership with a 50 ms
one-shot. Persistent mismatch gets at most three reprobes with 100/250/1000 ms
backoff, then a warning; every return to native/ANSI from pending/detached (a
new attach) resets that budget.
Matched renderers have no background reconciliation timer.
It does not restart while `process.stdin.isPaused()` indicates an external UI
owns the tty; lookup/reprobe completions are generation-bound. An observer that
exits is replaced, because another client's `attach-session -d` detaches control
clients too: the plugin looks up the pane's session again (the pane may have
moved) and reattaches after 100/1000/5000 ms, and any view report resets that
budget. Listeners/timers are disposed on session replacement, shutdown,
observer failure, and after the third failed reattach, which warns.
`/terminal-reprobe` repeats negotiation manually. The extension leaves the
caller environment unchanged, honors startup `PI_TUI_NATIVE=0`, and terminates
its observer on session shutdown. No omp source changes or private-field
patches are required. Real omp 18.8.3 PTY acceptance covers automatic native
to ANSI to native, mixed viewers, split/zoom, retained app PID/session/draft,
and an existing transcript entry rendered by both backends. Two real omp
instances were exercised in side-by-side and top/bottom layouts: both text,
zoom either pane to native, unzoom back to text, then close one and restore the
remaining pane to native, with independent session/draft/transcript retention.
Real external-editor acceptance reproduced the old plugin reclaiming input
while the editor was live and confirmed the corrected plugin waits for exit.
A controlled transient split during hello negotiation reproduced `ansi/native`
actual/desired mismatch before and `native/native` convergence after the fix.
Real omp 18.8.4 PTY acceptance additionally covers native window/session/pane
rename prompts, UTF-16 prompt edits, cancel and colon commands without replacing
the outer surface, 20 native window switches without additional hello queries,
and prefix swap/break-pane, split/zoom/unzoom, and mixed/plain viewer removal
returning to native. A 2,000-resize stress run (including 1x1, status messages,
and a rename prompt) retained the app PID and ended with a live native document
and no protocol errors; it did not reproduce the reported server crash.
The installed rsttyd browser terminal does not advertise TSP: browser smoke
verified its real ANSI rename prompt; native rendering was verified with the
protocol-aware PTY surface simulator, not a visual Tern renderer.
Post-review real-omp acceptance also verified newline/tab paste cursor mapping,
host undo/submit, vi command mode after the escape timer, message-over-prompt
ownership, and a transient split/zoom without restarting the TUI. A further
2,000-resize run kept the server/native document alive with no TUI restarts.
Deterministic observer runtime smoke verified bounded recovery across exhausted,
pending/detached, and manual-reprobe states.
Real omp 18.12.6 acceptance through the rsttyd native view reproduced the
plugin 0.1.4 observer exiting on a later `attach-session -d`, after which a
split left omp native under the "zoom this pane" note; with the reattach, the
same split switched omp to text and closing it returned to native. Five
back-to-back `-d` attaches, a pane moved to another session, and a reattach
that kept failing (three attempts, then the warning) were also exercised.

omp 19.2 rebuilt its UI: a widget factory no longer receives the TUI, the
renderer is chosen once in `startHost`, and neither a terminal message nor
`suspend` changes it afterwards. When the factory yields no TUI the plugin
takes the restart path instead. It reads `nativeRendering()` from
`@oh-my-pi/pi-tui` and obtains the interactive mode by standing in once for
`InteractiveMode.prototype.refreshTranscriptPresentation` while calling
`ctx.ui.refreshTranscript([])`; that mode's `restart()` is omp's `/restart`
(`execvp` in place, `--restore` of the session file, draft text carried over).
Both host modules are imported inside the function so that an omp without
those exports still loads the plugin, which then warns once. The observer
subscribes to `#{pane_tsp_view} #{pane_in_mode} #{window_zoomed_flag}
#{window_panes}`; the legacy path reads only the first field.
The restart path restarts omp whenever its renderer differs from a `native`
or `ansi` view. Native under `ansi`, where viewers see the grid note, never
restarts for a pane mode and waits 300 ms when another pane shares the
unzoomed window, 5 s for causes the formats do not name (menus, prompts, a
plain viewer). Text under `native` waits 1 s. Either then waits in 1 s steps
until `ctx.isIdle()`, no message is pending and stdin is not paused.
`RMUX_OMP_RESTARTED=<view>:<ms>` travels through the exec and is removed from
the new process's environment at session start; a process restarted for a
view that still differs from it within 10 s warns instead of restarting
again. `/terminal-reprobe` restarts into the pane's view when it differs and
the agent is idle. Without a reachable `restart()` the plugin names `/restart`
once.
Real omp 19.2.0 acceptance through the rsttyd native view, plugin 0.2.0, rmux
0.7.0: native start; copy mode for 7 s without a restart; a split restarting
idle omp into text within 0.6 s; `/terminal-reprobe` restarting into native;
a split during a 20 s bash turn restarting only after the turn ended, with
the transcript restored; a typed draft carried across the restart; and a
process started with a fresh `ansi` marker warning instead of restarting.
omp 19.1.1 with the same file switched text and native across a split in one
process. Plugin 0.2.1, rmux 0.7.1: split, closed split, split, zoom and unzoom
restarted into text, native, text, native and text in turn (0.4 s into text,
1.2 s into native), and a text process started with a fresh `native` marker
warned instead of restarting.

The executable installs panic/fatal reporting for both process roles before
starting the client/internal server. Reports go to an owned state directory
under absolute `XDG_STATE_HOME` or `$HOME/.local/state`, with 0600 files and forced
backtraces independent of `RUST_BACKTRACE`/`-v`. No env/terminal-content dump is
included. Fatal diagnostics are saved before debug logging. Release builds
keep line tables; OS-signal/OOM termination needs OS diagnostics/core dumps.

Transitions hold pane input until matching ready, with a 64 KiB admission bound
and tty backpressure. A missing completion after five seconds closes projections
and shows a diagnostic plus the last real grid, not a fabricated usable program
view. Detached native documents remain retained; a broker-aware program's frame
credits require actual draws from the viewer in use and are never acknowledged
without viewers.
`capture-pane` still captures the grid, not a semantic transcript. Replay and
automated fake-terminal checks do not replace the real omp/Tern smoke acceptance.

The G11 command framework (`rmux-server::cmd`) ports the handwritten configuration
lexer and grammar, argument parsing and printing, the 92-command metadata registry,
target resolution, linked command queues, the 308 default bindings, configuration
barriers and hook insertion/monitors. Command bodies remain G20/G21; the absent
server, format and model groups connect through explicit parser, model and runtime
traits, rather than placeholder production objects. Oracle comparisons use private
sockets with `-f/dev/null`; parser fixtures compare `source-file -n -v`, and binding
fixtures compare `list-keys` and `list-keys -N`. Prepared command state releases its
client lease explicitly on completion or cancellation. Hook option removal frees
the value, destroys its monitor sink/set, then unlinks the option. For C invalid-union
or empty-string under-read paths, percentage helpers return a normal numeric error
instead of dereferencing invalid storage.
The lexer preserves C's entrypoint distinction: a signed buffer byte `0xff` is
EOF, while file `getc` returns byte 255. `source-file` uses the buffer path, so
oracle fuzz comparisons use that same path; file parsing is exercised separately.
Variable-name byte classification uses safe libc ctype bridges under the startup
locale, checked for every byte against C in C and UTF-8 locales.
`parse::OptionsParseContext` uses G09's actual option store and global environment;
the host supplies condition formatting, home lookup and verbose output through
`ParseServices`. Default-key initialization errors must be fatal at the host
boundary. Update pinned binding data with
`python3 crates/rmux-server/src/cmd/key_bindings/generate_defaults.py <key-bindings.c> <defaults.rs>`;
its `--check` mode compares decoded literals independently of Rust formatting.
The ignored `parser_fuzz_ten_minutes_parseonly_oracle_status` test accepts
`RMUX_CMD_FUZZ_SECONDS` and `RMUX_CMD_FUZZ_SEED`; two 300-second runs with seeds
1 and 2 provide the ten-minute parser/oracle acceptance run within bounded jobs.

The G13 layout port (`rmux-server::layout`) keeps the cell tree in the server
arena (`Server.layout_cells`, `LayoutCellId`) and reaches the window and pane
model through the `LayoutHost` trait, implemented for `model::Server` in
`layout/host.rs`. `tree.rs` is `layout.c` (split, destroy, resize, spread,
floating cells, tile and untile), `custom.rs` is `layout-custom.c` (v2 JSON and
legacy v1 strings with the rotate-and-add checksum, byte-exact parse causes)
and `set.rs` is `layout-set.c` (the seven presets). C unsigned wrap is kept
where it is observable (float clamping, tiled sizes); one deliberate deviation:
a float split in a window too small for its borders reports `no space for a new
pane` where the pinned server crashes. Differential tests start a private
oracle server and compare `#{window_layout}`, the control-client v1 dump, the
window size and every pane's geometry after each step of split, `new-pane`,
`resize-pane`, `resize-window`, preset and kill sequences, plus a seeded random
walk; they skip when `oracle/bin/tmux` is missing. `parse_fuzz_never_panics`
accepts `RMUX_LAYOUT_FUZZ_SECONDS` and `RMUX_LAYOUT_FUZZ_SEED`.

The G14 server runtime extends the existing model `Server`; it does not wrap a
second object graph. A single-threaded mio loop owns generational registrations,
monotonic timers and deferred callbacks. Rejected null endpoints complete reads
as EOF and writes immediately; regular files advance in bounded 64 KiB turns.
Pane parsing restores the client root before synchronous effects, hooks and
control notifications. Command queues run to a fixed point before client redraw
and the exit predicate. ACLs use verified socket credentials (UID before the
primary GID), and jobs complete only after both child status and output closure.
Freeing a live job and killing all jobs signal owned child PIDs with SIGTERM;
transferring a job moves its PID and descriptor without signaling or closing them.

Attached client terminals participate in the same event loop: `ClientTty`
readiness drains queued tty output and decodes outer-terminal keys and replies;
`ClientTtyTimer` delivers start, clipboard, flow-control and escape timers.
Read/write interests are rearmed from the tty state, and client teardown cancels
registrations and timers. The UI oracle compares the scene before detach restores
the outer screen, so border/status/prompt/menu rendering—not the detach message—
must match the pinned binary.
Applied terminal features (including UTF-8) synchronize back to the client flags
and format snapshot. Control reads deliver data before a later EOF callback, so
queued size changes take effect before the client enters its exiting state.
On macOS, FIFO read readiness supplements kqueue with bounded select checks,
so writer closure removes control clients from format loops even without input.


Client/server transport uses RMUX version 1 frames: a 16-byte little-endian
header, a 32768-byte physical maximum, explicit string lengths and owned
SCM_RIGHTS descriptors. Legacy command and file size budgets remain separate
from framing overhead. There is no imsg compatibility backend or TMUX runtime
namespace alias. File transfers retain deferred completion and late write-error
acknowledgments; the CLI owns original standard descriptors so requested closes
close the originals, not extra duplicates.

Server startup deliberately re-executes the current binary through a hidden
internal selector instead of returning into Rust after `fork`. The lock-file
protocol, inherited environment and cwd, socketpair initial peer, foreground
`-D` behavior and listener-error handshake remain shared with ordinary startup.
The fresh server process calls `setsid`; prepared pane/job/pipe launches execute
only prebuilt child actions and never return to arbitrary Rust in the child.

Live format expansion reads client, command-item and mouse snapshots, retains
owners synchronously, and uses the same job registry for asynchronous output,
cycle timers, cancellation and hourly cleanup. Configuration errors and shell
command output enter the G18 view-mode driver: owned unlimited-history backing,
plain or VT-parsed appends, CRLF between appends and anchored viewport scrolling.
Copy/view mouse drags use resolved pane geometry and cancellable 50 ms edge
timers; mode commands retain their queue event, including raw mouse fields.

## Releases

Run this on a clean `main`:

```sh
scripts/release.sh            # patch bump; also minor, major or X.Y.Z
```

It bumps `version` under `[workspace.package]` in the root `Cargo.toml`,
refreshes `Cargo.lock`, commits `chore: release v<version>`, pushes, waits for
CI on that commit (re-running failed jobs once, since the timing tests flake on
busy runners), then tags `v<version>`, pushes the tag and waits for the release
workflow. When the `Cargo.toml` version has no tag yet, it releases HEAD as
that version without a bump, so after a CI failure you fix it and run the
script again.

`.github/workflows/release.yml` (also runnable by hand with a `tag` input)
fails unless the tag is `v` + that version, since `rmux update` compares the
two. It runs no tests; CI already did. Targets:

- `aarch64-apple-darwin` on `macos-latest`, `MACOSX_DEPLOYMENT_TARGET=11.0`.
  Homebrew's utf8proc has no `.a`, so the job builds utf8proc v2.11.3's
  `libutf8proc.a` and sets `RMUX_UTF8PROC_STATIC_DIR`; `rmux-sys/build.rs` then
  links it statically instead of asking pkg-config.
- `x86_64-unknown-linux-gnu` on `ubuntu-22.04` and `aarch64-unknown-linux-gnu`
  on `ubuntu-22.04-arm`, built with `cargo zigbuild --target <target>.2.17`
  (cargo-zigbuild 0.23.4, zig 0.17.0) so they link against glibc 2.17
  (`RMUX_GLIBC`) instead of the runner's 2.35. Never musl; rmux relies on
  glibc wcwidth and locales.

Builds set `RMUX_DEFAULT_TERM=tmux-256color` (no host probe) and
`RMUX_GIT_SHA` to the 12-character commit, used when git is unavailable.
Each binary must print `rmux next-3.9` for `-V` and `rmux <version> (` for
`rmux version`, start and kill a detached server, and link only system
libraries: `otool -L` without utf8proc, `/opt/homebrew` or `/usr/local`;
`readelf -d` NEEDED within libc, libm, libgcc_s, the ld-linux loader and the
sonames glibc 2.17 still ships apart (libpthread, libdl, libutil, librt), and
no `GLIBC_` symbol version above `RMUX_GLIBC`.

Assets: `rmux-<tag>-<target>.tar.gz`, holding only `rmux` at the root, plus
`SHA256SUMS` from `sha256sum`. `rmux update` fetches
`https://github.com/pgkt04/rmux/releases/latest` (redirect to
`/releases/tag/<tag>`) and `/releases/download/<tag>/<asset>`.
`RMUX_UPDATE_BASE_URL` replaces the `https://github.com/pgkt04/rmux` prefix;
it is a test hook for serving fake releases, not a user setting. When the new
binary's exported plugin differs from the current binary's bundled one,
`rmux update` prints
`the bundled omp plugin changed; run: rmux update-plugin, then restart omp`.

## Pinned oracle

Supply an existing tmux git checkout containing the pin. The build script uses
`git archive` into `oracle/build-*`; it never builds in your checkout. Install
C build tools, autoconf, automake, pkg-config, libevent, ncurses and utf8proc
(macOS requires utf8proc). Then:

```sh
TMUX_SRC=/path/to/tmux sh scripts/build-oracle.sh
oracle/bin/tmux -V
```

The macOS oracle uses utf8proc widths, not libc wcwidth, with sixel and jemalloc
off. Its generated binary is ignored by git.

## Regress harness

```sh
cargo run -p rmux-harness --bin regress -- \
  --source /path/to/tmux --binary oracle/bin/tmux \
  --test new-session-base-index.sh --json harness/runs/oracle-one.json
cargo run -p rmux-harness --bin regress -- \
  --source /path/to/tmux --binary target/debug/rmux --rmux \
  --baseline harness/baseline/oracle-macos.json \
  --test new-session-base-index.sh --json harness/runs/rmux-one.json
```

Omit `--test` for all 201 tests; repeat it to select a chunk. `--timeout` sets a
positive per-test limit in seconds (default 120). Each script runs sequentially
from a temporary archive, never the tmux checkout. stdout/stderr, elapsed time,
exit code and pass/fail/timeout are written to JSON. A failing suite exits 1.
Isolated temp directories and exact recorded sockets are used for server cleanup;
the upstream socket-path test intentionally also checks a unique default `/tmp`
socket. Timeout cleanup terminates only the script's own process group, falling
back to killing the script and exact-socket cleanup if group signals are denied.
`RMUX_TEST_TMPDIR` overrides the short `/tmp` harness root; keep its path short
enough for Unix socket limits.
Three upstream scripts (`display-message-client.sh`, `terminal-feature-utf8.sh`,
`new-session-environment.sh`) start clients with `env -i`, which drops the
harness `TMUX_TMPDIR`; the `TEST_TMUX` wrapper restores an unset (not empty)
namespace TMPDIR so those clients reach the server started under the harness
root instead of `/tmp/tmux-<uid>/`. Scripts themselves remain unchanged on
oracle. Note that macOS `/usr/bin/mktemp` ignores `TMPDIR`, so scripts that set
`TMUX_TMPDIR=$(mktemp -d)` place their (unique, self-cleaned) socket directories
under the per-user `/var/folders/.../T/` rather than the harness root.

`harness/regress-manifest.toml` is the checked-in classification: unchanged,
namespace-mapped, or adapted. The raw-imsg configuration-client-loss test runs
its equivalent RMUX identify-then-malformed-command fixture from
`harness/fixtures/`; the original causal log assertions remain unchanged.
Namespace mapping is applied
only with `--rmux` and printed per test. It preserves `TEST_TMUX`, terminfo names
and command behavior. Anchored `-V` program-name stripping maps `^tmux ` to
`^rmux `; the shared `#{version}` value remains `next-3.9`. Oracle
failures/timeouts from `--baseline` are reported as
`oracle-fail`, not rmux failures. `cargo test` validates exact manifest coverage
against a fresh pinned archive; set `TMUX_SRC` to your checkout.

`harness/baseline/oracle-macos.json` is the unedited output of one full run
(`--timeout 240`, 2026-10-04 UTC) against the oracle on this Mac: **201 pass,
0 fail, 0 timeout**, about 25 minutes wall time. An earlier run reported
`display-message-client.sh` and `terminal-feature-utf8.sh` failing; both were
caused by the harness (`env -i` clients lost `TMUX_TMPDIR`, see above), not by
upstream, and both pass by hand in a clean environment. These are host-specific
observations, not Linux claims.

## Differential harness and probes

`rmux_harness::differential::compare` starts two binaries on separate temporary
sockets, applies the same ordered commands and compares status/stdout/stderr.
`Step::WaitForPaneOutput` polls each server's capture for expected output with a
five-second limit; G21 cat fixtures use complete output markers before capture
or reset instead of relying on sleeps. Socket guards send `kill-server` even
when startup or a test panics; the regress runner also guards recorded sockets
on early errors. Teardown checks compare last-session exit, `kill-server`, and
panic cleanup against the oracle and verify the server and pane processes exit.
The unit tests prove oracle-vs-oracle parity for display, capture-pane and
list-panes, and deliberately change a session name to prove mismatch detection.
They use `oracle/bin/tmux` or `RMUX_ORACLE`; without an oracle they print a skip.

```sh
cargo test -p rmux-harness differential -- --nocapture
cargo run -p rmux-sys --example readiness
```

Measured readiness and pinned C grid layouts, reproduction commands and the
macOS EventLoop decision are in [docs/p0-probes.md](docs/p0-probes.md).

G19 chooser modes share the pinned tree engine: styled/aligned prefix columns,
boxed help and previews, live menu continuations, libc byte search, preserved
tags and scroll position, and top/bottom mode prompts. Window trees squash
session groups unless `-G`, preserve hidden-pane filter matches with `-h`, and
dispatch swaps and destructive prompt actions only after restoring mode state.
Customize filters apply at initialization; option reset walks the displayed
owner and its parents. Buffer and customize editors likewise spawn with their
mode state restored before modal zoom or resize.
`RMUX_BINARY=target/debug/rmux cargo test -p rmux-harness --test g19_modes_rest`
compares actual attached inner-client screens against the oracle, including
styles, rather than detached panes' backing screens. Clock captures reject
witnessed second rollovers; fixed wall-time oracle fixtures are not bundled.

ISC licensed; the tmux notice is retained in `LICENSE`.
