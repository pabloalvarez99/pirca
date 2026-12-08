# Design

This document was written before the code. It records the shape that was chosen, the shapes that
lost, and the tradeoffs that a later reader might mistake for oversights.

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
- The real directory is never written before `commit`. A crash at any point leaves it untouched.
- Enforcement comes from the kernel, not from parsing the command.

## Usage (caller's view)

A person wraps an agent that runs with every permission:

```console
$ cd ~/code/app
$ pirca run -- claude --dangerously-skip-permissions -p "upgrade the lockfile and fix the tests"
...
pirca: step 1 exited 0 after 4m12s, 14 changed, 3 added, 2 deleted
pirca: /home/you/code/app is untouched. Review with `pirca diff`, apply with `pirca commit`.
$ pirca diff --stat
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
seal the upper directory             -> strip kernel bookkeeping, hash contents, name the layer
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
- A sealed layer is immutable, so any number of heads and mounts can share it.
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
- We accept a stat index of the root at open, a cost that grows with the number of files, in
  exchange for detecting edits made to the real directory while a workspace is open.
- We accept a deny list in the seccomp filter in exchange for running unmodified developer
  tools. The namespaces carry the isolation and the filter removes kernel attack surface.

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

- Is hashing large build outputs at seal time acceptable, or should the digest be computed on
  demand? To be decided with measurements.
- overlayfs allows 500 layers. Long sessions need squashing of old layers. What should the undo
  horizon be?
- Ubuntu 24.04 restricts unprivileged user namespaces through AppArmor. pirca can detect this
  and explain it, but cannot work around it.
- The root directory can be edited by its owner while a workspace is open. overlayfs leaves the
  behaviour of a mounted lower directory undefined when it changes. Is an optional snapshot of
  the root at open worth its cost?

## Next implementation step

Build `sys` and `jail::run` until `pirca run -- id` prints the caller's uid from inside a new
user, mount, PID and network namespace with the home directory absent.
