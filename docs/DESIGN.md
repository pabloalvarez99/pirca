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

A person wraps an agent that runs with every permission:

```console
$ cd ~/code/app
$ pirca run -- claude --dangerously-skip-permissions -p "upgrade the lockfile and fix the tests"
...
pirca: step 1 exited 0 after 4m12s, wrote 14 files, deleted 2 paths. /home/you/code/app is untouched.
$ pirca status
$ pirca diff
$ pirca commit
```

A person works in the transactional shell:

```console
$ pirca shell
pirca:0 app$ rm -rf src tests
pirca:1 app$ :undo
back at step 0
pirca:0 app$ make test
pirca:1 app$ :diff --stat
pirca:1 app$ :commit
```

An agent gets the same shell as tools, over the Model Context Protocol:

```json
{ "mcpServers": { "pirca": { "command": "pirca", "args": ["mcp"] } } }
```

The agent calls `exec`, reads the result, and calls `undo` when a step made things worse.

A script, or an agent that only has a shell, calls the same thing from the command line. Each
call is one step, and the next one starts in the directory the last one ended in:

```console
$ pirca exec --json 'cd api && cargo test -q'
{"step":4,"exit":{"code":101},"status":101,"stdout":"...","stderr":"...","truncated":true,
 "wrote":3,"deleted":0,"rolled_back":false,"cwd":"/home/you/code/app/api","wall_ms":8211}
$ pirca output 4 | less
```

An orchestrator runs four attempts from the same state and keeps the one that passes:

```console
$ pirca race -n 4 --judge 'cargo test -q' -- ./agent.sh "fix the flaky test"
lane 2 passed the judge after 1m58s and became step 3
```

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

### Flow of one step

```
take the head lock
fold the journal                     -> chain of layers from the head's state down to the root
build the jail from the policy       -> an overlay of that chain with a fresh upper directory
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
| Mount namespace built from an empty tmpfs | Reading anything that was not put in the view. The home directory is not in it. |
| Overlay on the root directory | Writing to the real files. Writes land in the layer. |
| PID namespace with pirca as init | Seeing or signalling host processes. Leftover processes die with the step. |
| Network namespace with loopback only | Any connection out, unless the policy shares the host network. |
| seccomp filter | Nested namespaces, mounts, kernel modules, keyrings, bpf, terminal injection. |
| Landlock | A second fence on the same paths, in case a mount is wrong. |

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

### What it deliberately does not do

- It does not parse or judge commands. A command is opaque.
- It does not run a daemon. Machine-wide limits use lock files that the kernel releases when a
  process dies.
- It does not make `/tmp` or the private home transactional. Only the root directory is.
- It does not merge. `commit` applies one head and refuses when the real directory changed
  underneath the paths it would write.
- It does not make a commit atomic against a crash. A commit is resumable, and each file changes
  atomically.

### Interface depth

The public surface is about fourteen verbs. Behind them sit the namespace setup, overlay
semantics, a BPF assembler, journal recovery and conflict detection. A caller never orders
operations: each verb takes its own locks, folds the journal and appends its event.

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
- We accept that pirca cannot read a file of yours that belongs to a group other than your own
  and whose mode shuts you out, in exchange for never changing a mode. A user namespace maps
  one group. `chmod u+r` in a step is the way through.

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
dies in between, the workspace refuses new steps and refuses `discard`, and `commit` finishes
the work when it is run again. Writing is idempotent: it compares what is on disk with what
should be there and does only what is missing.

A debug build has named crash points. `tests/cli.rs` aborts a commit at six of them: before the
first write, after the first removal, at the second and fifth write, after the flush, and after
`Committed` is recorded. Each time the next run must leave the real directory equal to what the
jail showed.

### Only the root is transactional

The jail's home directory and `/tmp` belong to the workspace and persist across its steps, but
they are not versioned. Toolchain directories such as `~/.cargo` appear as overlays whose writes
stay in the workspace. `undo` does not rewind any of them. Making them transactional would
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
in a jail of its own. The shell that connects them is data. The line runs through a wrapper
that reports, on a pipe the line itself cannot reach, the directory and the exported variables
it ended with. The step records them, and the next line starts there. The state belongs to the
step and not to a process, so `undo` rewinds the shell with the files, and a fork continues
with a shell of its own. A line that is killed reports nothing, and the shell stays as it was.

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

- The mount options of one overlay must fit in a page, which allows about 440 layers. Long
  sessions need old layers squashed into one. What should the undo horizon be?
- A commit does not carry hard links, extended attributes or the holes of sparse files. A file
  with two names in a layer becomes two files.
- A step that changes the mode of the root directory itself leaves no trace in its layer.
- Ubuntu 24.04 restricts unprivileged user namespaces through AppArmor. pirca can detect this
  and explain it, but cannot work around it.
- The root directory can be edited by its owner while a workspace is open. overlayfs leaves the
  behaviour of a mounted lower directory undefined when it changes. Is an optional snapshot of
  the root at open worth its cost?

## Next implementation step

The interactive shell, with its own line editor, and the MCP server. Both are thin. They call
the same step that `exec` calls.
