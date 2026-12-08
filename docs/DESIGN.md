# Design

The first version of this document was written before the code. It records the shape that was
chosen, the shapes that lost, and the tradeoffs that a later reader might mistake for oversights.
The section "What building it changed" records the decisions that only the implementation could
force, each with the measurement or the test behind it.

## Problem

An AI agent that edits code needs a shell. The operator has two choices today. An approval prompt
on every command makes the agent useless for long tasks. A flag that skips the prompts lets the
agent do anything the operator's account can do. People who run many agents pick the flag and then
spend their time on the damage: a deleted directory, a token read from the home directory, forty
sessions that push the load average past 130.

The missing piece is what a database gives a client. The agent should be able to do anything inside
a boundary, and the operator should decide afterwards whether any of it becomes real.

Constraints the design must honor:

- Linux only, no root, no daemon, no container runtime. One binary with zero dependencies.
- Agent agnostic. Anything that can run a command can use it: a person, a coding agent, an
  orchestrator, a CI job.
- The real directory is never written before `commit`. A crash before that leaves it untouched.
  A crash during a commit leaves it partly written, the journal says so, and running `commit`
  again finishes the job.
- Enforcement comes from the kernel, not from parsing the command.

## Usage (caller's view)

A person wraps an agent that runs with every permission. The agent's own program needs the
network and its key inside the jail, and the person names both:

```console
$ cd ~/code/app
$ pirca run --net host --env ANTHROPIC_API_KEY -- \
    claude --dangerously-skip-permissions -p "upgrade the lockfile and fix the tests"
...
pirca: step 1 exited 0 after 4m12s, wrote 14 files, deleted 2 paths. /home/you/code/app is untouched.
$ pirca status
$ pirca diff
$ pirca commit
```

This first example is the sketch the design started from, and its output is invented. No
agent's own program has run under `pirca run` yet. The open questions say what that needs.

A person works in the transactional shell:

```console
$ pirca shell
pirca: opened a workspace on /home/you/code/app
pirca:0 $ rm -rf src tests
[step 1: deleted 2 paths]
pirca:1 $ :undo
main moved from step 1 to step 0. A commit would write nothing.
pirca:0 $ make test
passed
[step 2: wrote 1 file]
pirca:2 $ :diff --summary
A test.log  7 B
pirca:2 $ :commit
committed step 2: wrote 1 path (1 added) to /home/you/code/app.
```

An agent gets the same shell as tools, over the Model Context Protocol:

```json
{ "mcpServers": { "pirca": { "command": "pirca", "args": ["mcp"] } } }
```

The agent calls `exec`, reads the result, and calls `undo` when a step made things worse. The
last line of every answer is pirca's, and it names what the command changed:

```text
exec {"command": "sed -i s/hello/goodbye/ src/main.rs && rm .gitignore && grep -n goodbye src/main.rs"}
2:    println!("goodbye");
[pirca: step 1 exited 0 after 222ms, wrote 1 file, deleted 1 path: D .gitignore, M src/main.rs.]

undo {}
main moved from step 1 to step 0. A commit would write nothing.
```

An agent with two ideas tries both at once with `race`. Each line runs in a lane of its own,
on a copy of the current state, and the first lane that passes the judge is kept:

```text
race {"commands": ["sed -i 's|sum(prices) / len(prices)|max(prices)|' calc.py",
                   "sed -i 's|sum(prices) / len(prices)|sum(prices)|' calc.py"],
      "judge": "python3 test_calc.py"}
lane 2 passed. Its line exited 0 after 60ms and wrote 1 file (step 1). The judge exited 0 after 59ms (step 3).
lane 1 was stopped. Its line exited 0 after 86ms and wrote 1 file (step 2). The judge was interrupted by signal 15 after 34ms (step 4).
[pirca: lane 2 won after 127ms. Its line is step 1, and the workspace is there now. It changed M calc.py.]
```

A script, or an agent that only has a shell, calls the same thing from the command line. Each
call is one step, and the next one starts in the directory the last one ended in:

```console
$ pirca exec --json 'cd api && cargo test -q'
{"step":4,"exit":{"code":101},"status":101,"stdout":"...","stderr":"...","truncated":true,
 "wrote":3,"deleted":0,"rolled_back":false,"cwd":"/home/you/code/app/api","wall_ms":8211}
$ pirca output 4 | less
```

An orchestrator runs several attempts from the same state and keeps the first that passes.
Every lane runs the same line and is told its number:

```console
$ cat try.sh
#!/bin/sh
# Three guesses at the fix, one for each lane.
case $PIRCA_LANE in
  1) sed -i 's|sum(prices) / len(prices)|max(prices)|' calc.py ;;
  2) sed -i 's|sum(prices) / len(prices)|sum(prices)|' calc.py ;;
  3) sleep 20; sed -i 's|/ len(prices)|* 1|' calc.py ;;
esac
$ pirca race -n 3 --judge 'python3 test_calc.py' ./try.sh
pirca: 3 lanes race from step 0 of main.
pirca: lane 2 passed. Its line exited 0 after 94ms and wrote 1 file (step 1). The judge exited 0 after 282ms (step 3).
pirca: lane 1 was stopped. Its line exited 0 after 141ms and wrote 1 file (step 2). The judge was interrupted by signal 15 after 310ms (step 4).
pirca: lane 3 was stopped. Its line was interrupted by signal 15 after 430ms and changed nothing (step 5).
lane 2 won after 464ms.
main moved from step 0 to step 1. A commit would write 1 path (1 modified).
```

In place of `./try.sh` an orchestrator puts the command that starts an agent, and each lane
gets an agent of its own. The lanes that lost stay in the log, and `pirca goto 2` takes
lane 1's attempt after all.

Three verbs look at the workspace itself and at the machine it runs on. `pirca verify` reads
every layer again and compares it with the journal. `pirca replay` runs the steps again and
says which of them change the same files. `pirca selftest` tries, from inside a jail on the
machine at hand, what a jail is there to refuse.

## Shape

### Data

Everything pirca knows about a directory lives in one append-only file, the journal. Each line is
one event and carries the hash of the previous line. The current state is a fold over those
events. No other file is a source of truth.

```
Event     = Opened | Stepped | Moved | Forked | Dropped | Committing | Committed | Discarded
State     = a node in a tree. The root is the directory as it was when the workspace opened.
            Every other node is its parent plus one layer.
Layer     = a directory holding what one step changed: new files, replaced files, and
            markers for deleted names. A layer never changes after it is sealed.
Head      = a named cursor on a state. `main` exists from the start. `undo` moves a head to its
            parent. A step adds a child and moves the head onto it.
Workspace = journal + layers + heads, for one root directory.
```

Undo, redo, branches and races are the same operation on this structure: a head moves along the
tree. Nothing is copied and nothing is deleted until the workspace closes.

The record of a step holds what it takes to run the command again: the command, the directory
it started in, the variables its shell had exported, and the state it ran on.

### Flow of one step

```
take the head lock
fold the journal                     -> the layers from the head's state down to the root, the
                                        oldest of them as one squash when a mount cannot take all
build the jail from the policy       -> an overlay of those layers with a fresh upper directory
run the command inside               -> exit status, resource usage, output
seal the upper directory             -> strip kernel bookkeeping, hash contents, write the manifest
append `Stepped` to the journal      -> the head now points at the new state
release the head lock
```

The jail module has one entry point, `jail::run(spec, command)`. It hides the namespaces, the
mount table, `pivot_root`, the seccomp filter, Landlock, the init process and output capture.
The spec is plain data. One module, `policy`, turns the user's settings into a spec, and no
other module knows where toolchains live or which paths are masked.

### What the kernel enforces

| Mechanism | What it stops |
| --- | --- |
| User namespace, one mapped uid | Any path to real root. Setuid binaries gain nothing. |
| No capabilities, an empty bounding set, `no_new_privs` | Gaining a privilege inside the jail, for a caller who is root too. |
| Mount namespace built from an empty tmpfs | Reading anything that was not put in the view. The home directory is not in it. |
| Overlay on the root directory | Writing to the real files. Writes land in the layer. |
| PID namespace with pirca as init | Seeing or signalling host processes. Leftover processes die with the step. |
| Network namespace with loopback only | Any connection out, unless the policy shares the host network. |
| IPC, UTS and cgroup namespaces | The host's shared memory and message queues, its hostname, its tree of control groups. |
| Read-only covers in `/proc` | Writing the kernel's settings, which file modes alone keep from a caller who is root. |
| seccomp filter | Nested namespaces, mounts, kernel modules, keyrings, bpf, the kernel's log, terminal injection. |
| Landlock, from Linux 5.19 | Creating, changing or removing anything outside the writable paths, when a mount is wrong. From Linux 6.12, connecting to an abstract Unix socket made outside the jail. |

`pirca selftest` tries these rows from inside a jail on the machine at hand, with two
exceptions. It does not try the IPC, UTS and cgroup namespaces. And where the mounts hold, a
write never gets as far as Landlock, so a test with a seeded fault tries that fence.

### Invariants and where they live

- All `unsafe` is in `sys`. The crate denies it everywhere else.
- pirca never starts a thread. `jail::run` checks this before it forks, because the child keeps
  running Rust code after the fork.
- A sealed layer is immutable, so any number of heads and mounts can share it. That includes
  its modes. pirca never changes a mode to get at a file.
- Setup fails closed. If any mount or restriction fails, the command does not run.
- The journal is validated when it is read. Code past that boundary trusts the folded tree.
- The on-disk form of a layer (whiteout devices, the opaque attribute) is known to `store::layer`
  only. `diff` and `commit` use its reader and never touch the kernel's encoding.
- A squash is a cache. Only a mount reads it, and removing one loses nothing.
- The system calls a jail refuses are listed once. The filter is assembled from that table, and
  `selftest` makes every call in it.
- A commit begins only after the kernel has said that every directory it changes can be
  written. Nothing reaches the real directory before the journal says that a commit began.

### What it deliberately does not do

- It does not parse or judge commands. A command is opaque.
- It does not run a daemon. Machine-wide limits use lock files that the kernel releases when a
  process dies.
- It does not make `/tmp` or the private home transactional. Only the root directory is.
- It does not merge. `commit` applies one head and refuses when the real directory changed
  underneath the paths it would write.
- It does not make a commit atomic against a crash. A commit is resumable, and each file changes
  atomically.
- It does not limit memory or CPU time. A step has a limit on the number of its processes and,
  when asked, on how long it runs. There are no control groups.

### Interface depth

The public surface is twenty-two verbs. Behind them sit the namespace setup, overlay
semantics, a BPF assembler, Landlock rules, journal recovery, conflict detection, the squashing
of layers and admission control. A caller never orders operations: each verb takes its own
locks, folds the journal and appends its event.

## Synthesis decision

Three shapes were sketched.

**A. A daemon that owns every session**, with the CLI, the shell and the MCP server as clients of
a socket. It gives a real run queue and live status. It lost because state would live in two
places (memory and journal), because an interactive terminal has to be proxied through the
daemon, and because every client would depend on the wire protocol.

**B. The journal is the kernel.** No process outlives a command. State is a fold over an
append-only log. This is the base.

**C. Portable backends** behind traits (namespaces, bubblewrap, macOS sandbox, containers). It
lost because the backends agree on very little, so the interface would be either shallow or
dishonest, and because nothing outside Linux could be tested here.

From A, pirca keeps machine-wide admission control, rebuilt without a daemon: a fixed set of slot
files and a load gate. From C, it keeps narrow seams for tests (a clock, a load source) and no
public plurality.

## Tradeoffs accepted

- We accept Linux only in exchange for enforcement that does not depend on a container runtime.
- We accept one forked process tree per step, with a few milliseconds of mount setup, in exchange
  for having no state outside the journal.
- We accept that a process cannot survive from one step to the next in exchange for a guarantee
  that nothing leaks between steps.
- We accept hashing every changed file when a layer is sealed in exchange for replay that can
  prove two runs produced the same bytes.
- We accept that `commit` closes the workspace in exchange for never having to rebase layers onto
  a changed base.
- We accept that conflict detection rests on file change times in exchange for opening a
  workspace in constant time. An index of the root at open would cost time proportional to the
  tree, and it would be the wrong baseline, because a step sees edits made after the open.
- We accept a deny list in the seccomp filter in exchange for running unmodified developer
  tools. The namespaces carry the isolation and the filter removes kernel attack surface.
- We accept that a function, an alias or a variable that is not exported does not carry from
  one line of the shell to the next, and that the shell has no job control, in exchange for a
  shell whose whole state is in the journal and goes back with `undo`.
- We accept that a line which calls `exit`, or which is killed, leaves the shell's directory
  and variables as they were, in exchange for a shell in the jail that dies of Ctrl-C as any
  program does.
- We accept that the MCP server answers one call at a time, and that a command's output
  arrives when the command has ended, in exchange for a server with one thread and no state
  of its own. Calls that arrive while a command runs wait their turn.
- We accept that pirca cannot read a file of yours that belongs to a group other than your own
  and whose mode shuts you out, in exchange for never changing a mode. A user namespace maps
  one group. `chmod u+r` in a step is the way through.
- We accept that every lane of a race seals its layer, the lanes that lose too, in exchange
  for lanes that are ordinary steps. After a race each of them can be read, compared and
  gone to.
- We accept that the load gate takes every lane for one running process, in exchange for a
  scheduler that needs no daemon and knows nothing about what a lane runs.
- We accept that a file an earlier step wrote gets a second name and a new change time when a
  squash is built, in exchange for a squash that copies no data.
- We accept that a commit writes the modes a step set, setuid bits included, in exchange for a
  real directory that is exactly what the jail showed. `status` names those bits.
- We accept one whole read of the journal in every process, about 5 µs a record, in exchange
  for having no copy of the folded tree on disk to keep true.
- We accept that `replay` puts back the root directory and nothing else, in exchange for steps
  that record a hash of their files and not a copy of the machine.
- We accept that a second Ctrl-C does not cut short the recording of a step, in exchange for
  never losing a command that ran. Measured on the development machine under load, recording
  took 0.5 seconds after a command that wrote 20,000 small files and 2.4 seconds after one
  that wrote a file of 1 GiB.

## What building it changed

### Mounts are placed by descriptor, never by path

The first jail created mount points with `mkdir -p` under the new root. A review of that code
found the hole. A command can leave a symbolic link in its private home or in `/tmp`, both of
which persist across steps. The next step's setup would follow that link, and while the old root
is still attached, the link can lead back to the host.

Every target is now resolved with `openat2(RESOLVE_IN_ROOT)` inside the new root, and every source
inside the host's root. Binds are `open_tree(OPEN_TREE_CLONE)` followed by `move_mount`, both on
descriptors. New file systems are mounted on a staging directory and moved into place the same
way. A planted link makes the step fail with a setup error. It cannot redirect a mount. This
raised the minimum kernel to Linux 5.12.

### Layers are not flushed to disk, and the journal says which records are

overlayfs flushes the whole file system of the upper directory when it is unmounted. With eleven
overlays in a jail, the init process took 2.9 seconds to exit on btrfs. The `volatile` mount
option removes that flush.

pirca then decides durability record by record. `Opened`, `Committing`, `Committed` and
`Discarded` wait for the disk. `Stepped` does not. A power cut can therefore lose the last steps
or tear a layer. The chain of hashes is what makes that acceptable: the journal names the digest
of each layer's manifest, and the manifest names the hash of each file. `commit` reads every file
it is about to write and checks it against that chain before the first byte reaches the real
directory. A step whose layer is gone is reported with the last whole step to go back to.

### A manifest per layer

Sealing a layer writes one line per path: kind, mode, size and SHA-256. The digest of a layer is
the hash of that text. The manifest is what lets `diff` and `commit` work without mounting
anything: a view of any state is computed in user space from the manifests of its chain, by the
same rules the kernel applies. `tests/model.rs` checks that claim against the kernel. It runs
random file operations in the jail over several steps, with undo and redo in between, commits,
and requires the real directory to be exactly what the jail showed.

Hashing was the bottleneck of sealing. A portable SHA-256 spent about 3.8 seconds of CPU per
gibibyte on the development machine. The SHA extensions of x86-64 and ARMv8 bring that to about
0.58 seconds, measured as user CPU time for sealing one 1 GiB file. A test compares the two
implementations on every length from 0 to 300 bytes and around the block boundaries.

### Conflicts are judged by the kernel's own file clock

`commit` must refuse to overwrite a real file that changed after the step that replaced it,
because that step never saw the newer version. Each step records when it started, and a real
file whose change time is at or after that moment is a conflict.

The comparison has to be exact in both directions. A script that writes a file and calls pirca
a millisecond later must not get a false conflict. An edit that lands while the command runs
must not be missed. Two facts about Linux make that harder than it sounds. The clock that
stamps files moves once per timer tick and runs up to a tick behind the precise clock. Since
Linux 6.13 a file's stamp can also come from the precise clock.

The first implementation compared two readings of the coarse clock. A probe wrote a file, took
the mark, and compared. It reported a false conflict in 232 of 3,000 rounds on tmpfs and 302 of
3,000 on btrfs, on Linux 7.2. The final rule reads the precise clock when a step begins and
then waits until the coarse clock has passed that reading. Every earlier write is stamped before
the mark, and every later write at or after it. The same probe reports 0 false conflicts and 0
missed edits in 3,000 rounds on both file systems, with a mean wait of 1.6 to 2.2 milliseconds.
A unit test repeats the check 300 times on every run.

The rule depends on the file system taking its stamps from the local kernel. A network file
system stamps files with the server's clock, and there the rule can err in either direction.

### A commit is resumable, and the tests kill it to prove it

`commit` records `Committing`, writes, flushes the file system, records `Committed`, and removes
the workspace. Each file is copied beside its destination and renamed over it. If the process
dies in between, the workspace refuses new steps and refuses a plain `discard`, and `commit`
finishes the work when it is run again. Writing is idempotent: it compares what is on disk with what
should be there and does only what is missing.

A debug build has named crash points. `tests/cli.rs` aborts a commit at six of them: before the
first write, after the first removal, at the second and fifth write, after the flush, and after
`Committed` is recorded. Each time the next run must leave the real directory equal to what the
jail showed.

### Only the root is transactional

The jail's home directory belongs to the workspace and its `/tmp` to the head. Both persist
across steps, but they are not versioned. Toolchain directories such as `~/.cargo` appear as
overlays whose writes stay with the head. `undo` does not rewind any of them. Making them transactional would
multiply the layers per step for state that is cache by nature.

### pirca reaches files through the kernel, not by changing their modes

A command may leave any mode on what it writes. `chmod 000` on a directory shuts out its own
owner, and pirca runs as that owner. pirca still has to hash that directory's files, compare
them, copy them out at commit and delete them at discard.

The first answer was to lift the mode, do the work and put the mode back. By the third
milestone that existed in eight places: sealing, listing, hashing, removing a tree, reading for
a commit, writing into a read-only directory. Each one handled the file or its parent, and none
handled a directory further up. A ninth place, the read that feeds `diff`, had no lift at all.
A long run of the model test stopped on a directory that a step had closed with `chmod 644`.
That failure was the test's own. Trying the same by hand showed a real one. A step that ran
`mkdir x; echo hi > x/f; chmod 644 x` left a state that `diff` and `commit` refused with
"Permission denied". Nothing was written, and the state could not be committed.

The eight places are gone. Before any verb runs, pirca moves into a user namespace of its own,
where the caller's uid and gid are the only ones. There the kernel honours the capability that
overrides mode bits, for files whose owner and group both exist in the namespace. Those are the
caller's own files. Measured on Linux 7.2: a file of mode 000 inside a directory of mode 000 is
read, and a file is created in that directory, with both modes untouched. `/etc/shadow` stays
unreadable. So does a file of the caller's that belongs to one of their other groups, which is
the tradeoff listed above. The jail is built from inside that namespace as before, and its
command still starts with no capabilities.

This also closed two windows. A sealed layer used to change for an instant while pirca read it,
and another head could have mounted it in that instant. A commit used to change the mode of a
real directory to write into it, and a crash at that moment would have left it changed.

The model test now closes directories on purpose, and compares the tree twice: as its modes
leave it, and opened up. The second listing of the jail's side runs on a fork, so the head that
is committed keeps its modes.

### The shell an agent calls lives in the journal

An agent does not hold a terminal open. It makes separate calls, and each `exec` runs one line
in a jail of its own. The shell that connects them is data. The line runs through a wrapper that
reports the directory and the exported variables it ended with, on a descriptor that is closed
for the programs the line starts. The step records them, and the next line starts there. The
state belongs to the step and not to a process, so `undo` rewinds the shell with the files, and
a fork continues with a shell of its own. The report is the last thing the wrapper does. A line
that is killed, or that ends the shell itself with `exit`, reports nothing, and the shell stays
as it was.

The `eval` that runs the line is on the first line of the wrapper. bash numbers the lines of
an error from the line the `eval` is on, so an error in the third line of what was given says
"line 3".

The descriptor is kept away from the line so that nothing writes to it by accident. It is no
secret. bash holds a copy at another number while the line runs, and a line that writes a
report of its own there and exits sets the directory and the variables of the next line.
That was tried, and it is what `cd` and `export` do. pirca checks the report's form and
takes a directory that does not exist as one that is gone.

A captured command reads from `/dev/null`, so a line that waits for input ends instead of
hanging. Its output goes to two files in the workspace as it arrives, up to 64 MiB a stream.
What `exec --json` returns is bounded. A stream that does not fit comes back as its beginning
and its end, cut at line breaks, around one line that says how much is missing and that
`pirca output STEP` prints it all. An agent that receives a megabyte of build log loses the
context it needed to act on it.

Two details came from running it on a loaded machine. The time limit of a command first counted
from the creation of the jail, and a 0.4 s limit expired before the command printed its first
line. Init now reports the moment the command starts, and the limit counts from there. And when
the reader of `pirca exec` goes away, as in `pirca exec yes | head`, pirca stops the command
and reports the status a shell would, 141.

### The interactive shell keeps nothing of its own

`pirca shell` is a loop around the step that `exec` calls, and it holds nothing between two
prompts. Before each prompt it folds the journal and takes three things from it: the step the
head is at, the directory, and the exported variables. So `:undo` takes the directory and the
variables back with the files. What a second `pirca` does to the workspace from another
terminal shows at the next prompt, and if it ends the workspace, the shell says so and leaves.
A script piped into `pirca shell` goes through the same code as a person typing. The scripted
tests cover the logic, and the terminal tests cover only what a terminal adds.

A line that starts with a colon and a letter is a pirca command. `:diff` calls the function
that `pirca diff` calls. The one difference is where the workspace, the directory and the head
come from. The shell hands over its own, and the command line looks them up. Both use one
table of verbs. Three of them, `run`, `exec` and `shell`, are what a line of the shell already
is, and the table refuses them there.

Every line is a new shell process in a new jail. What carries over is what the journal
records. A function, an alias or a variable that is not exported is gone at the next prompt,
and there is no job control.

A workspace opened from a subdirectory runs its first line there, as a command typed in any
shell runs where it is typed. From the second line on, the journal says where.

### A line editor without a library

pirca has no dependencies, so it cannot link readline. The editor is 1,700 lines of this
repository: a decoder for the bytes a keyboard sends, a buffer that moves by characters, words
and lines, a history with reverse search, completion, and the code that draws.

Drawing is where an editor is wrong without anyone noticing. A cursor that is one cell off
looks right until the line wraps. So the tests read the screen and not the bytes.
`tests/support/vt.rs` is a terminal in 150 lines: a grid of cells, a cursor, the line wrap that
xterm delays until the next character arrives, and the control sequences the editor sends. One
unit test draws 1,800 random lines, with double-width characters, combining marks and line
breaks in them. It draws them in 300 rounds of six, each round at a random width from 4 to 33
columns and each line over the one before. After every line the grid must equal what that line
gives on a clear screen, with the cursor in the cell the editor meant. The integration tests
start the real binary on a pseudo terminal, type at it, and feed what comes back to the same
grid.

A terminal written for the tests shares the assumptions of the code it tests. The same sessions
were also run by hand inside tmux 3.8, down to a window of 20 columns with double-width
characters at its right edge. tmux showed the same rows and the same cursor cell. That check is
not automated.

Three choices show at the keyboard. The terminal is in raw mode only while a line is read, so a
command finds it as the person set it up. Pasted text arrives marked by the terminal and is
inserted, never run, whatever line breaks it contains. And each prompt starts with a mark and a
row of spaces. They put the prompt on a row of its own when the last command printed no final
line break, and leave no trace when it did. zsh and fish do the same.

### Tab completes against the jail, not the host

Tab has to offer the files that the next command will see, and those are not the host's.
Inside the jail the home directory is the workspace's own and `/tmp` is the head's, a masked
path is hidden, and the root shows the state at the head. That state has the files that earlier steps
created, which are not in the real directory yet, and lacks the ones they deleted, which still
are.

Building a jail to list a directory would cost a process and a whole mount table for every
press of Tab. `shell::inside` answers without one. It takes the mount table that `policy`
computes for a step, creates nothing, and walks the path through the table. Under the root it
asks the view of the state, which is the code that `diff` and `commit` already rely on. Under a
bind it reads the host path that would be mounted there. Under a tmpfs it finds nothing. It
follows symbolic links by the jail's names, sixteen at most.

The answer is exact under the root. Elsewhere it is off in two known ways, and the worst either
does is offer a name that is not there or miss one that is. A toolchain directory is listed as
the real one, without what earlier steps installed into it. A symbolic link in a system
directory is followed on the host.

Completion replaces only the last component of the word under the cursor. What was typed
before it, such as `$HOME/` or `~/`, stays as typed, and the shell that runs the line expands
it.

### Ctrl-C has to reach a command that may not exist yet

At a terminal, Ctrl-C is a signal that the kernel sends to every process of the foreground
group. pirca leaves it to the command, as a shell leaves it to an editor or a debugger. pirca
reads its own copy from a descriptor and goes on to record the step when the command ends.

A test that pressed Ctrl-C the moment a line printed its first word passed on one run and
failed on the next, on a machine with a load average above 100. The key had been lost, and
`sleep 300` ran on. There were two causes, and both were pirca's.

The first is the time before the command exists. The jail's init process is pid 1 of its
namespace, and the kernel does not deliver SIGINT to a pid 1 that has no handler for it. While
init mounted the jail, a Ctrl-C reached pirca, which left it to the command, and init, which
never saw it. Then the command started. A script that pressed the key as soon as init existed found
`sleep 987` still running 15 seconds later in 8 of 8 rounds. Init now reports the moment the
command's process exists. A key that pirca reads before that report ends the step, with the
status the signal would have given the command. The same script: 8 of 8 rounds ended within
0.13 seconds, with status 130.

The second is bash. The wrapper that reports a line's directory used an `EXIT` trap. A bash
that runs a script dies of SIGINT, as any program does. Once an `EXIT` trap is set, it catches
SIGINT instead, and its signal table in `/proc` shows that. A program that bash starts is a
copy of bash until it replaces itself with that program, and for that moment it has bash's
handler. A Ctrl-C that arrives then does not kill the copy, and the copy goes on to become
`sleep`. bash, for its part, waits for the program, sees that it did not die of the signal,
and treats the key as one the program handled, which is what its manual says it does. In the
rounds where the key was lost, bash ran the rest of the line and ended with status 0.

This is measurable without pirca. bash 5.3 ran `eval "echo started; sleep 300"` on a pseudo
terminal and was sent Ctrl-C when `started` appeared, at a load average of 76 to 87. With
`trap true EXIT` in front of the line, `sleep` survived in 44 of 100 rounds. Without it, in 0
of 100. The same key in `pirca shell`, at a load average near 90, was lost in 30 of 60 rounds
before the change and in 0 of 60 after it. The scripts are in `probes/`.

The wrapper now reports after the line, with no trap, and that is where the rule about `exit`
in the tradeoffs comes from. bash offers no way back: `trap - INT` installs the same handler.
A test reads the signal table of the shell that runs a line and fails if SIGINT is caught
there.

The interactive shell adds a third case. It blocks its own signals for as long as it lives, so
that a pirca command is never cut in half, and it reads them from a descriptor. A blocked
signal stays blocked across `execve`. A command that inherited that mask could not be
interrupted at all. So pirca records the signal mask it was started with, before it changes
anything, and init gives the command exactly that mask.

### The MCP server holds a line to the client and nothing else

`pirca mcp` is the third way in, after the command line and the shell. It keeps nothing
between two calls. For every call it asks the store which workspace covers the directory and
reads that workspace's journal. A person can run `pirca status` in a terminal while the agent
works, take a step back there, or commit, and the agent's next call finds what the person
left. After a commit there is no workspace. The next `exec` opens one on the files as they
are now, and the agent's work goes on.

Most tools are verbs. The server has one table of tools, and an entry says where each
argument of a tool goes: to a word of the verb's command line, to one of its options, or
nowhere. The schema the client gets, the check of a call's arguments and the call itself are
all made from that entry. A tool that is a verb turns its arguments into the verb's words and
calls the function the command line calls. For that the verbs had to stop printing. Each one
now writes what it has to say into a string, and its caller decides where the string goes. A
unit test walks the table and fails when an entry names an option its verb does not have.

Two tools do their own work. `exec` runs the line as `pirca exec` does and then builds an
answer for a reader with a small context. Long output keeps its first and last lines.
Standard error gets a marked section. The last line is pirca's. It says how the command
ended and which paths it changed, the first six by name. A plain shell cannot tell a command
what it touched. `output` reads a stored stream by lines, from a line on, or only the lines
that contain a text.

Standard output belongs to the protocol, and one stray `println!` anywhere in the program
would corrupt it. The server's first act is to take standard output away. It duplicates
descriptor 1 to a private descriptor that is closed on exec, and points descriptor 1 at
standard error. After that, only the server's own writer can reach the client.

The client is heard while a command runs. The loop that waits for a command already watched
the command's pipes, a signal descriptor and a timer. It now also watches a descriptor that
its caller names, and the server names standard input. A cancellation of the running call
stops the command as a time limit does, with SIGTERM to everything in the jail and SIGKILL
two seconds later. The step is recorded as interrupted, with whatever it had changed, and
the call gets no answer, which is what the protocol asks for. A ping is answered when it
arrives. Any other request waits its turn, and a cancellation that names a waiting request
removes it.

The end of the input is not a reason to stop a command. A client that closes its end is done
asking, and it may still be reading. `printf '...' | pirca mcp` has to print every answer.
A client that wants the server gone sends SIGTERM. pirca reads that signal through a
descriptor while a command runs, so it stops the command, records the step, answers the
call and then exits with status 143.

By default the server offers no tool that ends the workspace. The agent proposes, and a
person commits from a terminal. `--allow-commit` adds `commit` and `discard` for an operator
who wants the agent to land its own work.

The protocol lets a tool carry hints about what it can change, and a client may ask a person
before it calls a tool that can destroy something. `exec` says that it destroys nothing and
reaches nothing outside, because a command changes the workspace only and every change there
can be taken back. It says the opposite as soon as the workspace's policy shares a directory
for real or gives commands the host's network.

The server speaks the four revisions of the protocol from 2024-11-05 to 2025-11-25, and it
offers tools only. Two reference clients have talked to it, the Python SDK at version 1.30.0
and the TypeScript SDK at 1.32.2. Both check every answer against their own schemas. The
scripts are `probes/mcp_client.py` and `probes/mcp_client.mjs`. Measured on the development
machine, ten of ten checks and nine of nine pass. One of them takes a running call back
through an abort signal after 1.5 seconds, and the next call is answered 1.5 seconds after
the first began.

One line with a batch of messages is refused. The 2025-03-26 revision allowed batches and the
next revision removed them. The message schema of the TypeScript SDK has no batch in it, so
that client cannot send one.

### A workspace that was opened for nothing is closed again

`run`, `exec`, the shell and the MCP server open a workspace when a command needs one. The
command can then fail to run at all, for example because the program does not exist or the
head named has never been made. That used to leave an empty workspace behind, which a person
found later with `pirca ls` and had to discard. The caller that opened a workspace now closes
it again when its first command could not run. The check is made under the journal lock with
every head held, so a workspace in which a step has landed in the meantime stays.

### A request for the policy a workspace already has is not a new request

A workspace's policy is fixed when it opens. pirca used to refuse any later command that
named a policy option, even one that named exactly what the workspace had. The MCP server
made that visible, because it passes the operator's options on every call. A request is now
refused only when it asks for something the open workspace does not give.

### A race is made of what the journal already had

`race` forks one head for each lane where the racing head stands. A lane runs its line as one
step on its own head. Then it runs the judge as a second step, and that step keeps no layer.
What the judge wrote is dropped without being read or hashed. When a lane passes, the racing
head moves onto that lane's first step and every lane's head is dropped. The journal records
all of it with events it already had: `Forked`, `Stepped`, `Moved` and `Dropped`. There is no
new event and no new file format.

So the lanes that lost are ordinary steps. `pirca log --all` lists them, `pirca diff --step`
and `pirca output` read them, and `pirca goto` takes one of them when the judge was wrong.
One `undo` takes the whole race back.

A lane's head is named after the racing head, with a dot and the lane's number, as in
`main.2`. The check on the names people give refuses a dot. A head with a dot is therefore a
lane, and a lane that a killed race left behind cannot be mistaken for someone's work. The
next race on the same head drops it.

The judge starts in the directory where the lane's line started, in every lane, wherever the
line went. It runs when the line failed or ran out of time too, because the judge decides and
the line's exit status does not. It does not run when the line was interrupted. Both see the
lane's number in `PIRCA_LANE`, and that variable does not enter the head's shell state.

### Lanes are copies of pirca itself

The lanes have to run at the same time, and pirca starts no thread. Three shapes were
weighed.

One process could watch several jails at once. The loop that waits for a command handles its
pipes, its time limit, the signals and the caller, all for one command, and it would have to
be rewritten for many.

The supervisor could start the pirca binary again for each lane, with options that only it
uses, and read JSON from each child. That is a second interface to keep in step with the
first.

The shape that was built forks. The supervisor calls `clone3` once per lane. The lane is the
same program on a copy of its memory, and it does what `pirca exec --head main.2` would do.
It takes the lock on its head, builds its jail and appends its step. No thread can be
holding a lock that the copy lacks, because there is no thread.

A lane sends no result back. The supervisor holds a pidfd for each lane, and when a lane's
process ends it reads the journal to see what the lane recorded. Two things are in no
journal: that a lane has to wait for a slot, and that pirca could not run a lane at all. A
lane says those through a pipe, as one line of JSON in one write of at most 4096 bytes. The
kernel keeps a write of that size whole, so two lanes that speak at once do not run into
each other. Only the supervisor speaks to whoever started the race.

The kernel ties everything a lane holds to the lane's process. Its slot and the lock on its
head are file locks. Its jail is a process namespace, and the kernel kills the first process
of that namespace when the lane ends, and with it every other process in it.
The lane also asks the kernel for SIGTERM when its parent dies, and then checks that the
supervisor still is its parent, because the supervisor could have died before the request.
A test kills the supervisor with SIGKILL in the middle of a race. The lanes stop, and the
next race on the head drops their heads and runs. Another test sends SIGINT to the whole
process group, as Ctrl-C does. Every lane records its step as interrupted and the race exits
with status 130.

The supervisor waits in one `poll` for a signal, for the caller, for the pipe and for the
end of any lane. The first lane it sees pass wins, and lanes that ended in the same instant
are taken in the order of their numbers. The other lanes get SIGTERM, which stops a lane's
command as a time limit does and records the step as interrupted.

The exit status is 0 when a lane won, 1 when none passed and 128 plus the signal when the
race was stopped. When pirca could run no lane and all of them failed in the same way, the
status is the one `pirca exec` would have given.

### The scheduler is a directory of lock files

Several races can run on one machine, each started by someone who knows nothing of the
others. A limit on how much they use together needs a count that survives the processes
that change it. With a daemon the count would live in its memory. pirca has none, so the
kernel keeps the count.

The store holds a fixed set of slot files, as many as the machine has processors unless
`PIRCA_SLOTS` names another number. A lane that runs holds an exclusive lock on one of them.
The kernel drops the lock when the lane's process ends, however it ends, so there is no
count to repair after a crash.

Slot 0 is given whenever it is free. One lane therefore runs whatever the load is, a race
always goes on, and a busy machine runs lanes one after another. The other slots are given
only while the load average is under a limit. The limit is the number of processors unless
`--max-load` names another, and `--max-load none` removes it.

The load average is an average over the last minute. It has not yet seen a lane that
started two seconds ago. Lanes that looked at that number alone would all start on the same
reading, and the load would pass the limit by as many lanes as were waiting. So each slot
file records when its lane was admitted, and a recent lane counts as `exp(-age / 60 s)` of a
running process. That is the part of it the kernel's average has not taken in yet, because
the kernel moves the average toward the current count by `1 - exp(-5/60)` every five
seconds. After three minutes a lane counts as nothing. Admissions are decided one at a time,
under a lock on a file named `gate`, so each decision sees the one before it. A lane that
may not start looks again every 250 milliseconds.

Admission reads the clock and the load through one small trait, and the tests give it a
machine they script. With one lane just started, a load of 4 under a limit of 6 and four
lanes waiting, one more lane is admitted. The reading alone would have let all four in.

Measured on the development machine, which has 16 processors and stood at a load average of
84 from other work. Three lanes of one second each ran one after another under the default
limits and took 3.6 seconds. With `PIRCA_SLOTS=2` and no limit on the load, four such lanes
ran two at a time and took 2.4 seconds. With no limits, a race of 16 lanes that each run
`true` took 462 milliseconds, the median of 15 runs of a release build. A race of one lane
took 43 milliseconds and `pirca exec true` took 40.

### A command that ran is a step, however often pirca is told to stop

While a command runs, the jail reads the signals that ask pirca to stop from a descriptor,
stops the command and returns. The step was then sealed and recorded with those signals no
longer held back. A second signal in that window ended pirca with a command that had run and
no step to show for it.

A race makes the window easy to hit. Ctrl-C reaches every lane through the terminal's
process group, and the supervisor, which got the same Ctrl-C, sends each lane SIGTERM as
well. The test that presses Ctrl-C on a race of three lanes failed once on the loaded
machine, with two steps recorded where three commands had run.

`step` now holds those signals back from the moment before the jail starts until the step
is in the journal. A signal that arrives after the command has ended waits. It is delivered
when the step is recorded, and pirca ends by it then. In a debug build, the environment
variable `PIRCA_TERM_AT=step-ran` makes pirca send itself SIGTERM at the point between the
command's end and the record. The test that uses it loses the step without the hold and
keeps it with the hold. After the change, the three tests that signal a race passed 25 times
out of 25 at a load average of 80.

### `redo` goes forward the way the head came back

`redo` used to move to the newest state that follows the current one. After a race the
newest states belong to lanes that lost and to the judge, and the head was never on any of
them. Each head now remembers, for every state it came back through, the state it came back
from. `redo` follows that way forward again, and where the head never came back it says
that there is nothing to redo. The memory is not a new event. It is folded from the `Moved`
events of the journal, when a head moves to a state behind it.

### `/tmp` belongs to a head

Commands used to share one `/tmp` for the whole workspace. Lanes run at the same time, and
two lanes that write the same name there would see each other. Every head now has its own
`/tmp`. A lane starts with an empty one, and it is removed with the lane's head. The private
home is still one for the workspace, so that credentials and caches put there are found by
every lane.

### An agent races lines of its own

On the command line every lane runs the same line and reads its number. An agent has
several different ideas more often than one script that takes a number, so the `race` tool
of the MCP server takes a list of lines, one for each lane. Both are the same request, a
line for each lane and a judge. That request can only be made of lines that make a race. An
empty line is refused, because it exits with status 0 and an empty judge would pass every
lane.

The supervisor's wait watches the client as the wait for a command does. A ping is answered
while the lanes run. A cancellation stops every lane, each lane records its step, and the
call gets no answer. The TypeScript SDK probe takes a race of three lanes back after 1.5
seconds. Measured, three of three lanes recorded that they were stopped, and the next call
was answered 1.6 seconds after the race began.

### `verify` reads every layer again

The journal is a chain of hashes, and reading it checks the chain. Each step names its layer by
the hash of the layer's manifest, and the manifest names the hash of every file. Until `verify`
existed, only `commit` followed that chain down to the files, and only for the paths it was
about to write. `verify` follows it everywhere. It hashes every file of every layer again and
compares each layer with what the journal recorded:

```console
$ pirca verify
journal  4 records, each holding the hash of the one before
         the last one hashes to 5fc3ff82713cc9e09e5b4c5be73ccbac17045017d65449b9424f68512dfafa12
layers   2 of 3 whole
         step 1: layer id0q1d43 hashes to d6b579e9, and the journal says e3dcd91d
           calc.py is not what the step wrote
outputs  3 of 3 whole
Step 0 is the last one behind main with every layer whole. `pirca goto 0` continues from there.
```

A journal that lost its last lines still reads as a journal, because nothing in a record says
that another one follows. So the report prints the hash of the last record. That one value
stands for the whole file, and someone who kept it can tell the loss.

What a step printed is not hashed. `verify` checks that each stored stream is there and has
the size the journal recorded.

Measured with a release build on the development machine, `verify` took 66 ms on a session of
1,000 small steps and 0.96 s on layers that hold 50,000 files.

### A session has no ceiling on its steps

The options of one overlay mount must fit in a page. That is about 440 layers with the names
pirca gives them, and the kernel takes 500 at the very most. A session of an agent is longer.
The first version of this document left that as an open question.

When a state has more than 128 layers behind it, pirca combines the older ones into one
directory, a squash, and the mount gets the squash in their place. A squash holds what the
view of that state works out from the manifests: for every path, the word of the newest layer
that says something about it. No file is copied. Every entry is a second name, a hard link,
for the file in the layer it comes from.

A squash is a cache, and the journal does not know it exists. It is named after the state it
stands for, every head above that state can mount it, and only a mount reads it. `diff`,
`commit` and `verify` go on reading the layers. `verify` also compares each squash with what
its layers hold and removes one that differs. The next command builds it again.

A new squash leaves out the 16 newest layers. A head that goes back that many steps or fewer
still stands on it, and so does every lane of a race from there.

Two file locks make this safe with no daemon. Whoever builds or removes a squash holds an
exclusive lock on the directory that holds them all. A command holds a shared lock on the
squash it runs on for as long as it runs, and a squash that is locked stays.

Commands can see what follows from the hard links. Measured in a jail, a file that an earlier
step wrote had one link before a squash was built and two after it, and its change time had
moved to the moment of the build. git keeps change times in its index, so it has to compare
such a file by content once more. That is how git works and was not timed. What was checked
is that `git status` gave the same answer before and after. The store also has to be on a
file system that has hard links.

Measured with a release build, at a load average of 55 to 77. A session of 1,000 steps that
each write two small files ran through, with one squash on disk at the end. A squash is built
again from every layer behind it, so its cost follows the number of files the session has
written. With 50,000 files in the layers, the two steps that built one took 350 ms and
539 ms, against a median of 27 ms for the steps around them.

### `replay` runs a step again on the state it ran on

The journal says what each command was, where it started, what its shell had exported and
which state it ran on. That is all it takes to run the command again on that state. `replay`
does it for the steps behind a head and compares what each command changes this time with the
layer it left the first time, by their hashes:

```console
$ pirca replay
  step  again       time  command
     1  same        25ms  sed -i 's|sum(xs) / len(xs)|sum(xs) / max(len(xs), 1)|' cal…
     2  same        41ms  python3 -c "import calc; print(calc.mean([1, 2, 3]))" > mea…
     3  differs     19ms  date +%s%N > built-at.txt
          built-at.txt comes out different
3 steps run again: 2 came out the same, 1 did not. Nothing was recorded.
```

A step that comes out the same is one whose record explains its files. They are what the
command makes of the state before it. A step that differs depends on something no state
holds: the clock, the network, chance. For whoever is about to commit an agent's work, that
divides the changes into those the journal can produce again and those that have to be taken
as they are.

Every step runs on the state it first ran on, not on what the replay of the step before it
left. A difference in one step therefore says nothing about the next.

Nothing is recorded and no state is made. The commands run on a head of their own with an
empty `/tmp`, and what they write is dropped once it has been compared. The comparison
follows what the step kept. A step run with `--atomic` kept its files only if it succeeded,
and the judge of a race kept none, so for those the way the command ended is all there is to
compare. A step that was stopped before it ended is not run again, because what it had
changed by then was chance.

The state is the root directory and nothing else. The private home and the toolchain
directories are as they are now, not as they were when the step ran, so a step that read a
cache there can differ for that reason alone.

The exit status is 0 when every step came out the same and 1 when one did not.

### A process reads the journal once

A session of 1,000 steps showed every command getting slower as the journal grew. `pirca exec
true` used 13.3 ms of CPU with one step behind it and 40.9 ms with 1,000. One command folded
the whole journal several times, once for each thing it needed to know.

A process now keeps the tree it folded and the place where the journal ended. The next read
checks that the last record it read is still where it was, and reads on from there. If that
record is not there, the process reads everything again. What a process appends it applies
to its own tree first, so it never reads its own records back.

After the change the same command uses 10.5 ms and 18.1 ms. `pirca status` with 1,000 steps
went from 23.0 ms to between 9 and 13 ms. What is left is one whole read for each process,
about 5 µs a record. These are CPU times of pirca and its children, the least of 8 to 12 runs
of a release build. The machine stood at a load average of 55 to 90 from other work, and
there wall time says more about that work than about pirca. For scale, the median step of
that session took 32 ms of wall time over its first hundred steps and 38 ms over its last
hundred.

One limit comes with it. A record before the last one that changes while a process runs is
not seen by that process. The next whole read refuses the journal, and every new process and
every `verify` makes one.

### Init reports in whole lines

The jail's init and the command's process report to the supervising pirca on one pipe: that
the command exists, how it ended, or why the jail could not be built. A test failed once on
the loaded machine with "could not build the jail (R): ", which is two reports run together.

The cause was `writeln!` on a file that has no buffer. It makes one `write` for each piece of
its format, seven for one line of a failure report. Init and the command's process wrote to
the same pipe, and a line of one landed between the pieces of a line of the other.

Each line is now put together first and written with one call of at most 4,096 bytes, which
is as much as the kernel keeps whole on a pipe. The lanes of a race already spoke that way.
A unit test gives the writer a datagram socket, which hands over the bytes of every call
separately, and requires one call for each line.

### A second fence for writes

The mount table decides where a command can write, and it is enough when it is right.
Landlock is for the day it is not: a bind that lost its read-only flag, a mount that landed
one directory off. It is another part of the kernel and does not look at mounts. It looks at
the places its rules name, and it refuses to create, change or remove anything that is not
under one of them.

The rules come from the spec the mounts came from, so there is no second list to keep in
step with the first:

```text
a writable bind, a tmpfs, an overlay       everything under it
/dev/shm                                   everything under it
the devices in /dev, /dev/pts, /proc       writing to the files that are there
the command's own input and output         writing to it under its other names,
                                           /dev/stderr for one
anything else                              nothing
```

Init makes the rule set once the root is built, and it comes into force in the command's own
process, before the system call filter. Any failure other than a kernel without Landlock
stops the step.

The proof is a seeded fault. In a debug build, `PIRCA_FAULT=binds-lose-read-only` makes every
read-only bind writable. A test tries six kinds of write on a read-only path. Without the
fault the mount answers "Read-only file system" to all six. With it Landlock answers
"Permission denied" to all six, and the real directory is unchanged.

The limits are the kernel's. Rules only add up, so a read-only path inside a writable one, a
`--ro` directory under the home for example, has its mount and nothing more. For the same
reason the fence cannot leave `/proc/sys` out of `/proc`. Landlock has no rule for a file's
mode, owner, attributes or times, so those rest on the mount alone. And reading is not
fenced: whatever is in the view was put there to be read.

It needs Linux 5.19. Before that a rule could not allow a file to move from one directory to
another, which every build does, so on an older kernel the fence is not raised and `pirca
policy` says that the mounts stand alone. From Linux 6.2 cutting a file short is fenced too.
From 6.12 the same rule set keeps a command that has the host's network from connecting to
an abstract Unix socket made outside the jail. The display server listens on one.

`pirca exec true` used 10.9 ms of CPU before the fence and 10.5 ms with it. The fence costs
less than that measurement can tell apart.

### `selftest` tries the jail from the inside

Every line of the table of what the kernel enforces is a claim about a kernel, and the kernel
that counts is the one pirca runs on. `pirca selftest` opens a workspace on a directory of
its own inside the store, runs the pirca binary inside the jail as a step, and has it try
what a jail is there to refuse. Then it throws the workspace away. A second jail, with the
host's network, tries the abstract socket.

```console
$ pirca selftest
pirca 0.1.0 on Linux 7.2.15-4-omarchy x86_64. Each line is something tried from inside a jail on this machine.

the view
  ok  a file next to the root directory         is not there
  ok  the home directory                        is a private directory, not the real one
  ok  the processes of the machine              2 can be seen, and they are the jail's own
  ok  the network                               is a loopback of its own, and no route leads out
[...]
system calls
  ok  the filter                                is in force
  ok  changing the mount table                  refused: mount umount2 pivot_root open_tree move_mount
                                                fsopen fsconfig fsmount fspick mount_setattr
[...]
when the command has ended
  ok  a process it left running                 is gone
[...]
All 30 held.
```

The half that runs inside is harmless where the jail holds and where it does not. A refused
system call is made with every argument zero, so a call that gets through fails on its
arguments or does nothing. Files are opened for writing and nothing is written to them. A
process that is left running ends by itself after a minute.

The table of refused calls is the single list. The filter is assembled from it and `selftest`
walks it, so a call added to the filter is tried from then on with no further code.

A test that cannot fail proves nothing. In a debug build, `PIRCA_FAULT=no-filter` starts the
command without the system call filter. `selftest` then marks 11 of its 30 lines with `NO`
and exits with status 1, and a test requires that. The calls that still read as refused are
the ones this kernel refuses by itself to a process with no capabilities, loading a module for
one. `selftest` reports that a call was refused. It cannot say which part of the kernel
refused it.

A line that this kernel cannot give is marked `--` and never `ok`. Before Linux 6.12 the
abstract socket is reached, and its line says so.

Measured with a release build at a load average of 65, `selftest` took 104 ms at best and
124 ms in the median of 30 runs. Before the jail's root was assembled with one `pivot_root`
those figures were 137 ms and 190 ms, at a load average of 54 over 9 runs.

`selftest` tries what is on its list. A way out that nobody thought of is not on it.

### Root's commands are root, and nothing more

`selftest` was first run by a caller with uid 0, through `unshare -r`. One line failed: the
command held every capability of the jail's user namespace. For any other caller the kernel
takes them away when the command's program starts, because its uid is not 0. A process whose
uid is 0 gets back whatever its bounding set holds, and nothing had emptied that set. The
filter still refused the calls that change the mount table, and no way out is known. What was
false is the statement that a command has no capabilities. Init now empties its bounding set
and gives up every capability once the root is built, so nothing it starts can be given one.

Reading the jail for the same caller found a second thing. File modes are all that guards
`/proc/sys` and `/proc/sysrq-trigger`, and modes let root in. The parts of `/proc` that speak
for the whole machine are now mounted over themselves read-only. bubblewrap does the same, and
so does runc with the settings Docker gives it. Two files are hidden. `/proc/keys` listed the
caller's keyrings to any command, six of them in a user namespace like the jail's on the
development machine. `/proc/timer_list` shows root the pending timers of the whole machine.
The filter also refuses `syslog`, because a machine that does not restrict the kernel's log
lets anyone read it.

Only real root can try that cover, and the tests on the development machine do not run as
root. A test there reads the mount table. `sudo pirca selftest` opens the files themselves,
and the CI runs it. There a user's write to the kernel's settings is refused with EACCES, by
the mode of the file, and root's is refused with EROFS, by the cover.

Two things stay true when root runs pirca. A command of root reads whatever in the view only
root may read, `/etc/shadow` for one, and `selftest` marks that line `--`. And the jail
reaches only what root owns or everyone may use. Its user namespace maps one uid, so root's
power over other users' files does not come along.

The first run by real root met the second of those. The CI's checkout is under a home
directory with mode 750, and from inside the jail root could not open pirca's own program.
pirca said that the file "does not exist: Permission denied". The message now gives the path
and the error. When the caller is root it adds that the jail reaches only what root owns and
what everyone may use, and that pirca should be started by the user who owns the files.

In a directory that others may read, the jail is built, and root's commands read another
user's files and cannot change them. Appending to such a file ends with "Permission denied".
A new file and a deletion go through, and the commit writes them as root. That was seen with
a root made by `unshare --map-root-user --map-auto`, which is also how a test reaches the
message without privilege.

### A commit asks before it begins

That last point was tried on a directory the caller does not own, and it showed a trap. The
commit failed at its first file with "Permission denied", after the journal had recorded
that it began. The workspace then refused `discard`, because a commit that has begun may
have written part of the real directory, and `commit` could never finish.

A commit now asks the kernel, before it records anything, whether it may add and remove names in
every directory that gets a change. It asks with `faccessat2` and `AT_EACCESS`. libc's `access`
asks for the real uid and leaves the capabilities of the process out. Inside pirca's own user
namespace a capability is what opens the caller's closed directories, so `access` would say no
to a directory pirca can write. A directory that pirca cannot write is refused at once with the
workspace as it was, and whoever opens a workspace there is told when it opens.

What cannot be foreseen still stops a commit in the middle, a disk that fills up for one.
The error then says so and names two ways on: `commit` again once the cause is gone, or
`discard --force`, which gives up the rest and leaves what was written.

The same review of what a commit writes found that `status` showed a new file with the
setuid bit like any other file. A commit writes modes as the jail showed them, so the line
now says `mode 4755 (setuid)`.

### `pivot_root` visits every task of the machine, so the jail calls it once

A step that runs `true` used about 11 ms of CPU, and almost none of it was pirca's own code.
Timing the system calls one by one found where it went. `pivot_root` gives a new root to every
task that had the old one, so inside that call the kernel visits every task of the machine. A
script that makes the one call, in a namespace of its own, measured 2.7 ms of CPU on the
development machine, which had 7,594 tasks at that moment.

The jail made two. That is the sequence bubblewrap uses: pivot into a scratch tmpfs, assemble
the root in a directory of it, and pivot again to enter it. Now the tmpfs that takes the first
pivot is the root itself. The host's tree hangs in a work directory inside it while the view is
assembled, and then the work directory is detached and removed. The end is what it was: the
jail's root is the root of its mount namespace, read-only, with nothing under it and nothing
over it. A test reads that from the inside. No path of a view may lie in the work directory,
and a view that names one is refused.

Measured with both builds in turn, 200 runs of each, at a load average of 72 with 8,218 tasks:

```text
                      CPU, least   CPU, median   wall, least   wall, median
pirca run true
  two pivots            11.2 ms       13.9 ms       17.8 ms        37.6 ms
  one pivot              9.0 ms       11.4 ms       13.5 ms        31.2 ms
pirca exec true
  two pivots            14.1 ms       16.5 ms       20.9 ms        50.2 ms
  one pivot             12.1 ms       14.1 ms       17.4 ms        39.4 ms
```

The cost follows the machine and not the workspace. A machine with a tenth of the tasks would
pay a tenth for the call. That is inferred from the mechanism. It was not measured on another
machine.

The first comparison with bubblewrap came out wrong, and the reason is worth keeping. `bwrap`
seemed to use 2 ms of CPU where pirca used 11. The script asked the kernel for the CPU time of
the children it had waited for. bubblewrap's outer process ends without waiting for the process
that builds the sandbox, as `strace` shows, so the script never saw that time. It now registers
as a subreaper, inherits such processes and waits for them itself. Counted that way, 200 runs
of each in turn at a load average of 63 with 7,941 tasks, starting `true` costs:

```text
                                         CPU, least   wall, least   wall, median
true                                         0.5 ms        0.8 ms         4.0 ms
unshare -Urmpf --mount-proc true             1.6 ms        2.3 ms         7.3 ms
bwrap with /usr and /etc read-only,          8.3 ms       11.3 ms        26.0 ms
  /proc, /dev, a tmpfs and one directory
pirca run true                               9.4 ms       13.9 ms        32.3 ms
pirca exec true                             11.8 ms       14.9 ms        42.6 ms
```

On this machine a whole step of pirca, with its overlay, its journal record and its sealed
layer, costs about what bubblewrap costs to start a program. bubblewrap pivots twice, which
`strace` shows too.

### The top of the machine cannot be part of a view

Before the root's assembly was changed, the edge cases of the old one were run as a baseline.
One of them was broken. `pirca run --ro / -- cmd` put a bind of the whole machine over the view
that was already built. The command then saw the host's `/proc` and the real home, and the
project directory was no longer under its overlay. With `--share /` a command would have
written to the real files while pirca reported the directory as untouched.

`--ro`, `--share` and `--mask` now refuse `/` before anything opens. Every other path works as
before. One that contains the project or the home lands under them, because mounts are placed
in the order of their depth.

### A step looks at the layers it mounts

pirca does not flush layers, so a crash can lose one. Every step first looked at each layer
behind its state to see that it was still on disk. That is one look for each step behind the
state. `strace -c` counted the `statx` calls of `pirca exec true`: 56 with 2 steps behind it,
658 with 602.

A step now looks at the layers its mount names, and there are 128 of them at most. The older
ones stand behind a squash. A squash holds a second name for every file of those layers, so
the step reads nothing from them, and a crash loses the newest layers first. Every layer is
still looked at before a squash is built, and by `status`, `diff` and `commit`, which read
them all.

A test removes a layer that stands behind a squash. The next step runs, and its command reads
the file that layer wrote. `commit` names the lost step. Then the test removes the newest
layer, and the next step names that one.

A session of 1,000 steps that each write two small files was measured before and after, at
load averages of 82 and 67. The least CPU time a step used, of pirca and its children:

```text
                 before     after
steps 1-100      10.2 ms   10.5 ms
steps 901-1000   19.4 ms   17.4 ms
```

What still grows is the read of the journal. `pirca heads` does little else, and it used
1.2 ms of CPU with 1 step in the journal and 6.6 ms with 1,000, the least of 15 runs. The
journal of that session is 759 KiB. With the build that pivots once, the least wall time of a
step in the same session was 13.0 ms among the first hundred and 23.7 ms among the last.

### An agent with no other tools

Until here only client libraries had spoken to the MCP server. `probes/claude_code_mcp.sh`
gives Claude Code a project whose test fails and takes away every tool except the nine that
`pirca mcp` serves. With Claude Code 2.1.339 and Claude Haiku 5.5 the agent made two calls to
`exec`. The first ran the test and printed both files. The second rewrote `calc.py` with a
here-document and ran the test again, and it passed. The real `calc.py` still had the bug.
`pirca diff` showed the fix and `pirca commit` wrote it, both typed by a person.

Two things in the transcript are kept here. The agent began each line with a `cd` into the
project, which a step does without being told. It also ended each line with `echo "EXIT=$?"`,
so the status in pirca's last line was the status of `echo`. Step 1 reads `exited 0` although
the test in it failed. The agent took the failure from the output and went on correctly.

A second run went the same way, with two calls, the same `cd` and the same `echo` of the
status. That is two runs of one model on a task of two steps. It shows that a model can do its work through these tools. It does not show how
often, and no model has called `race` or `undo`.

### The first machines that were not the author's

Everything above was built and measured on one machine. It has x86-64 with 16 processors,
Linux 7.2, btrfs and bash as `sh`, and pirca never ran there as real root. The CI runs on
GitHub's Ubuntu 24.04 machines for x86-64 and for aarch64. They have Linux 7.0, ext4, two
processors, dash as `sh`, and root behind `sudo`. Six things failed there that had passed at
home.

| What failed | Why | What changed |
|---|---|---|
| A jail test expected status 1 and got 2 | Its line ran under `sh`. A redirection that fails ends a group of commands with 2 in dash and with 1 in bash. | The line prints what happened instead of a status. |
| Three race tests ran for minutes, and one failed | A machine gives races as many slots as it has processors. The tests ran three and four lanes that waited for each other, on two slots. pirca was right, and said "lane 2 waits. Every slot of this machine is taken, and it has 2." | Each race test brings its own slots through `PIRCA_SLOTS`. |
| Ctrl-C for a whole race reached nobody | The test sent it with `kill -INT -<group>`. The `kill` program there, from procps-ng 4.0.4, ended with success, and no process got the signal. | The tests call `kill(2)`. |
| The lints failed on aarch64 | An import that only the x86-64 lines of `selftest` use. | It moved into those lines. |
| A test of the filter failed on aarch64 | It tried call 60, which is `exit` on x86-64 and `quotactl` on aarch64. The filter was right to refuse it. | Each call in the test has its number on both. |
| `sudo pirca selftest` built no jail | Root's jail could not open a program under another user's home. | The message, as told under "Root's commands are root, and nothing more". |

The note on Debian's patch for that `kill` says the program read only the first digit of a
negative pid. The patch went upstream in procps-ng 4.0.5.

Three of the six were tests that took the author's machine for granted. One was a program
outside pirca. Two were in pirca, an import and a message. What the jail refuses, what the
journal records and what a commit writes did not change.

With those fixed, 272 tests pass on x86-64 and 271 on aarch64, where one test is about
x86-64 alone. As a user, `selftest` holds 30 lines on x86-64 and 28 on aarch64, which has no
x32 calls and no `int 0x80`. As root, the line about `/etc/shadow` becomes a `--`, and 29
and 27 hold. A second workflow builds a static binary with musl for each architecture. It
runs `selftest` with that binary, as a user and as root, and then a whole session from the
first command to the commit.

### One binary crate

The code started as a library with a thin binary. It is now a binary only. A library exports
every public item, so the compiler cannot report an unused one. With a single binary crate,
dead code is a warning the day it dies.

## Alternatives considered

- **Copy or reflink the tree per step.** Simple undo, and it works on any filesystem that
  supports reflinks. It costs time proportional to the tree on every step, and it cannot stop a
  process from writing outside the copy.
- **Intercept system calls with ptrace or seccomp notifications.** Portable across filesystems,
  but slow, and any call the interceptor forgets is an escape.
- **A FUSE filesystem that implements copy on write.** Full control over semantics. Every file
  operation would cross into userspace twice, and the filesystem itself becomes the largest
  piece of the project.
- **A project policy file inside the repository.** Convenient, but the agent can edit it, so a
  committed change could widen the next session. Policy comes from flags and from a user config
  outside every jail.

## Open questions and risks

- A squash is built again from every layer behind it, once every 112 steps. With 50,000 files
  in the layers that took 0.35 to 0.54 s. A squash that adds to the one before it would cost
  what the newer layers hold.
- Every command reads the whole journal once, about 5 µs a record. At 10,000 steps that would
  be 50 ms a command. The figure is arithmetic from the measured rate. No session longer than
  1,000 steps has been run.
- With the host's network on a kernel before Linux 6.12, a command can connect to the abstract
  Unix sockets of the host, and `selftest` reports it. `--net host` also reaches every service
  that listens on the machine. There is no network between none and all.
- A step has no limit on memory. A command can take all the machine has.
- When root runs pirca, a command reads what only root may read in the view. It cannot change
  a file that belongs to another user, and what it creates among such files is committed as
  root's.
- Every figure in this document was measured on one x86-64 machine. On aarch64 the CI runs
  the tests and `selftest` on one kind of machine, whose processor has the SHA-256
  instructions. Nothing was timed there.
- `selftest` does not try the IPC, UTS and cgroup namespaces, and it cannot try what nobody
  thought of.
- A commit does not carry hard links, extended attributes or the holes of sparse files. A file
  with two names in a layer becomes two files.
- A step that changes the mode of the root directory itself leaves no trace in its layer.
- Ubuntu 24.04 restricts unprivileged user namespaces through AppArmor. pirca can detect this
  and explain it, but cannot work around it.
- Ctrl-C does not stop a pirca command typed in the shell, such as a `:diff` of a large state.
  The shell reads the signal only when the command is done.
- After the terminal window changes size, the editor redraws the line, and rows of the old
  width can stay on screen above it.
- On a terminal that cannot be drawn on, with `TERM=dumb`, lines are read without the editor,
  and Ctrl-C at the prompt ends the shell. The workspace stays open.
- One agent has driven the MCP server through a product, in two sessions of two calls each.
  Longer tasks, other models and other products have not been tried.
- No agent's own program has run under `pirca run`. It needs the network and its credentials
  inside the jail. The network is all or nothing, and a key file that a program renews has to
  be shared for real, outside the transaction.
- The MCP server acts on one head. `race` gives an agent several attempts at once, and it
  cannot keep two lines of work side by side.
- A lane starts with the host's toolchain directories and an empty `/tmp`. It does not see
  what earlier steps of the head changed in a toolchain directory, and what the winning lane
  changed there is dropped with the lane's head. Only the root directory carries over.
- The lanes of a race share the workspace's private home. Two lanes that write the same file
  there see each other.
- A lane that runs `make -j16` adds sixteen running processes, and the load gate counts it
  as one until the load average has caught up.
- The answer to `race` names the step of every line and of every judge and carries none of
  their output. An agent whose lanes all failed calls `output` once for each.
- `race` cannot be called from inside `pirca shell`.
- A command can print a line that looks like one of pirca's own. Only the last line of an
  answer to `exec` is certain to be pirca's.
- A command's output reaches the agent only when the command ends. The protocol has progress
  notifications that could carry it earlier, and pirca does not send them.
- The wrapper of a shell line needs `env -0`, which GNU coreutils and busybox have. Only bash
  has been run as the shell of a line. dash has not.
- The root directory can be edited by its owner while a workspace is open. overlayfs leaves the
  behaviour of a mounted lower directory undefined when it changes. Is an optional snapshot of
  the root at open worth its cost?

## Next implementation step

A network that is neither closed nor the host's: a proxy inside the jail's network namespace
that lets through the names on a list. A limit on memory through control groups, where the
session delegates them. A squash that adds to the one before it and a checkpoint of the
folded journal, so that neither cost grows with the session. The judge's output in the answer
to `race`.
