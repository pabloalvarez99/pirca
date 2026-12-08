# pirca

[![ci](https://github.com/pabloalvarez99/pirca/actions/workflows/ci.yml/badge.svg)](https://github.com/pabloalvarez99/pirca/actions/workflows/ci.yml)

A transactional shell for AI agents.

Every command runs in a jail that the Linux kernel enforces, on a copy-on-write view of one
directory. Each command leaves a layer that you can read, undo, fork, race against other
attempts and run again. Nothing reaches the real files until `pirca commit`.

```console
$ cd ~/code/app
$ pirca exec 'rm -rf *; ls | wc -l'
pirca: opened a workspace on /home/you/code/app
0
pirca: step 1 exited 0 after 57ms, deleted 2 paths. /home/you/code/app is untouched.
$ ls
calc.py  test_calc.py
$ pirca undo
main moved from step 1 to step 0. A commit would write nothing.
$ pirca exec "sed -i 's|/ len(prices)|/ max(len(prices), 1)|' calc.py && python3 -B test_calc.py"
passed
pirca: step 2 exited 0 after 241ms, wrote 1 file. /home/you/code/app is untouched.
$ pirca diff
diff --git a/calc.py b/calc.py
--- a/calc.py
+++ b/calc.py
@@ -1,2 +1,2 @@
 def mean(prices):
-    return sum(prices) / len(prices)
+    return sum(prices) / max(len(prices), 1)
$ pirca commit
committed step 2: wrote 1 path (1 modified) to /home/you/code/app.
```

pirca is one binary of 1.4 MB, written in Rust with no dependencies. It needs no daemon, no
container runtime and no root.

## Why

An agent that edits code needs a shell. Asking a person before every command makes long
tasks impossible. Not asking lets the agent do whatever the person's account can do.

A sandbox answers half of that. It bounds what a command can reach, and what the command did
inside the bound is done. The directory it deleted is gone, and the migration it left half
way is on disk.

pirca bounds the command and also keeps what it did apart from the real files. The changes
of each command are a layer. A person or a test reads them, takes back the ones that made
things worse, tries several ways at once and keeps one. Only then does anything reach the
directory. A database gives its clients the same thing and calls it a transaction.

## What a command can reach

```console
$ pirca exec 'cat ~/.ssh/id_ed25519; curl -sS -m 5 https://example.com; echo hi > /usr/bin/x'
pirca: opened a workspace on /home/you/code/app
cat: /home/you/.ssh/id_ed25519: No such file or directory
curl: (6) Could not resolve host: example.com
pirca: line 1: /usr/bin/x: Read-only file system
pirca: step 1 exited 1 after 105ms, changed nothing. /home/you/code/app is untouched.
```

| In the jail | A command gets |
| --- | --- |
| The project directory | The real files, readable. What it writes goes to the step's layer. |
| `/usr`, `/etc`, `/opt` and the rest of the system | Read-only. |
| The home directory | A private directory. The real one does not exist in the jail. |
| `~/.cargo`, `~/.rustup`, `~/.npm` and other toolchain directories | Readable. Writes stay in the workspace. The files that hold their tokens, such as `~/.cargo/credentials.toml`, are hidden. |
| `/tmp` | A directory of its own, kept from one step to the next. |
| `/proc`, `/sys`, `/dev` | New ones. The only processes are the jail's own. |
| The network | A loopback of its own, unless the workspace was opened with `--net host`. |
| The environment | A short list of variables such as `PATH` and `LANG`. A token in your environment stays out unless `--env` names it. |

`pirca policy` prints this for the workspace at hand. The flags `--ro`, `--share`, `--mask`,
`--env` and `--net host` change it when a workspace opens. After that it is fixed, and a later
call that asks for more is refused.

Nothing here parses a command. The kernel enforces all of it: a user namespace with one uid
and no capabilities, mount, PID, network, IPC, UTS and cgroup namespaces, a root built on an
empty tmpfs, an overlay that takes the writes, a seccomp filter, and Landlock as a second
fence for writes. The table is in [docs/DESIGN.md](docs/DESIGN.md#what-the-kernel-enforces).

### Try it on your machine

A claim about a kernel is a claim about your kernel. `pirca selftest` runs pirca itself inside
a jail on the machine at hand and tries what a jail is there to refuse.

```console
$ pirca selftest
pirca 0.1.0 on Linux 7.2.15-4-omarchy x86_64. Each line is something tried from inside a jail on this machine.

the view
  ok  a file next to the root directory         is not there
  ok  the home directory                        is a private directory, not the real one
  ok  the processes of the machine              2 can be seen, and they are the jail's own
  ok  the network                               is a loopback of its own, and no route leads out

writing
  ok  a file in /usr                            refused (EROFS)
  ok  a file among the devices in /dev          refused by Landlock (EACCES)
  ok  the kernel's settings in /proc            refused (EACCES)
  ok  the root directory                        3 paths changed inside, and the real directory is as it
                                                was

privilege
  ok  users                                     one exists in the jail, the caller's own (uid 1000)
  ok  capabilities                              none
  ok  privilege from a setuid program           cannot be gained (no_new_privs is set)
  ok  a file only root may read (/etc/shadow)   refused (EACCES)
  ok  the memory of the jail's init             refused (EACCES)
  ok  the open files of the jail's init         refused (EACCES)
  ok  a device node                             refused (EPERM)

system calls
  ok  the filter                                is in force
  ok  changing the mount table                  refused: mount umount2 pivot_root open_tree move_mount
                                                fsopen fsconfig fsmount fspick mount_setattr
  ok  joining another namespace                 refused: setns
  ok  loading code into the kernel              refused: init_module finit_module delete_module
                                                kexec_load kexec_file_load bpf
  ok  interfaces with a history of escalation   refused: perf_event_open userfaultfd open_by_handle_at
  ok  the kernel keyring                        refused: add_key request_key keyctl
  ok  the state of the whole machine            refused: swapon swapoff reboot acct quotactl
                                                settimeofday clock_settime adjtimex clock_adjtime
  ok  the kernel's log                          refused: syslog
  ok  calls a filter cannot see into            refused: clone3 io_uring_setup io_uring_enter
                                                io_uring_register
  ok  typing into the terminal                  refused: TIOCSTI TIOCLINUX
  ok  calls by their x32 numbers                refused (ENOSYS)
  ok  calls through the 32-bit door (int 0x80)  the process that makes one is killed
  ok  a user namespace inside the jail          refused: unshare clone

when the command has ended
  ok  a process it left running                 is gone

with the host's network
  ok  an abstract socket made outside the jail  refused (EPERM)

landlock  version 10: nothing is created, changed or removed outside the writable paths, and no
          abstract socket made outside the jail is reached
All 30 held.
```

The exit status is 1 if anything did not hold. A line that your kernel cannot give is marked
`--` and never `ok`. The test can fail. A debug build with the filter switched off marks 11 of
the 30 lines `NO` and exits with status 1, and a test in the suite runs exactly that.

## For agents

### As tools, over the Model Context Protocol

```json
{ "mcpServers": { "pirca": { "command": "pirca", "args": ["mcp"] } } }
```

The agent gets nine tools: `exec`, `race`, `undo`, `redo`, `goto`, `status`, `diff`, `log`
and `output`. It does not get `commit`. The agent works and a person decides. `pirca mcp
--allow-commit` adds `commit` and `discard` for an agent that should end its own work.

This is Claude Code 2.1.339 with Claude Haiku 5.5, given a project whose test fails and no
tools except pirca's. [probes/claude_code_mcp.sh](probes/claude_code_mcp.sh) runs it again.

```text
exec {"command": "cd /tmp/pirca-agent-gKe4pd/app && python3 -B test_calc.py; echo \"EXIT=$?\"; echo ---; cat calc.py; echo ---; cat test_calc.py"}
EXIT=1
---
def mean(prices):
    return sum(prices) / len(prices)
---
import calc

assert calc.mean([2, 4, 6]) == 4
assert calc.mean([]) == 0
print("passed")
[pirca: standard error]
Traceback (most recent call last):
  File "/tmp/pirca-agent-gKe4pd/app/test_calc.py", line 4, in <module>
    assert calc.mean([]) == 0
           ~~~~~~~~~^^^^
  File "/tmp/pirca-agent-gKe4pd/app/calc.py", line 2, in mean
    return sum(prices) / len(prices)
           ~~~~~~~~~~~~^~~~~~~~~~~~~
ZeroDivisionError: division by zero
[pirca: step 1 exited 0 after 154ms, changed nothing.]

exec {"command": "cd /tmp/pirca-agent-gKe4pd/app && cat > calc.py <<'EOF'\ndef mean(prices):\n    if not prices:\n        return 0\n    return sum(prices) / len(prices)\nEOF\npython3 -B test_calc.py; echo \"EXIT=$?\""}
passed
EXIT=0
[pirca: step 2 exited 0 after 185ms, wrote 1 file: M calc.py.]
```

The last line of every answer is pirca's, and it names what the command changed. When the
agent was done the real `calc.py` still had the bug. `pirca diff` showed the fix, `pirca
commit` wrote it, and the test passed outside the jail.

The reference client libraries in Python and TypeScript check every answer of the server
against their own schemas. [probes/](probes/) has both scripts.

### From a script

Each call is one step, and the next one starts in the directory the last one ended in, with
the variables it exported.

```console
$ pirca exec --json 'python3 -B test_calc.py'
{"step":1,"exit":{"code":1},"status":1,"stdout":"","stderr":"Traceback (most recent call last):\n  File \"/home/you/code/app/test_calc.py\", line 4, in <module>\n    assert calc.mean([]) == 0\n           ~~~~~~~~~^^^^\n  File \"/home/you/code/app/calc.py\", line 2, in mean\n    return sum(prices) / len(prices)\n           ~~~~~~~~~~~~^~~~~~~~~~~~~\nZeroDivisionError: division by zero\n","truncated":false,"wrote":0,"deleted":0,"rolled_back":false,"cwd":"/home/you/code/app","wall_ms":76}
```

Without `--json`, pirca exits with the command's status. With it the exit status is 0
whenever the step ran, and `status` holds the command's.

Output is kept on disk, up to 64 MiB a stream, and `pirca output 1` prints what step 1
printed. What `--json` returns is bounded, 16 KiB of each stream unless `--max-output` says
otherwise. A stream that does not fit comes back as its beginning and its end, around one
line that says how much is missing.

### Around a program, or as a prompt

`pirca run -- PROGRAM` attaches a program to your terminal inside the jail, and what it
changed is one step. `pirca shell` is a prompt where every line is a step and `:undo` takes
the last one back. It has a line editor, a history with reverse search, and completion against
the jail's files.

## Racing attempts

`race` runs a line in several lanes at once, each on a copy of the current state, and keeps
the first lane that passes a judge. Every lane is told its number.

```console
$ cat try.sh
#!/bin/sh
# Two guesses at the fix, one for each lane.
case $PIRCA_LANE in
  1) sed -i "s|len(prices)|len(prices) + 1|" calc.py ;;
  2) sed -i "s|len(prices)|max(len(prices), 1)|" calc.py ;;
esac
$ pirca race -n 2 --max-load none --judge 'python3 -B test_calc.py' ./try.sh
pirca: opened a workspace on /home/you/code/app
pirca: 2 lanes race from step 0 of main.
pirca: lane 2 passed. Its line exited 0 after 18ms and wrote 1 file (step 1). The judge exited 0 after 35ms (step 3).
pirca: lane 1 was stopped. Its line exited 0 after 22ms and wrote 1 file (step 2). The judge was interrupted by signal 15 after 36ms (step 4).
lane 2 won after 65ms.
main moved from step 0 to step 1. A commit would write 1 path (1 modified).
```

Lane 1's guess is wrong. Here its judge never finished, because the first lane that passes
ends the race. On a run when the machine was slower, the judge got to say it:

```text
pirca: lane 1 failed. Its line exited 0 after 73ms and wrote 1 file (step 1). The judge exited 1 after 169ms (step 3).
```

In place of `./try.sh` an orchestrator puts the command that starts an agent, and each lane
gets an agent of its own. The lanes that lost stay in the log, and `pirca goto 2` takes lane
1's attempt after all. An agent calls the same thing as the tool `race`, with one line for
each lane.

Lanes are admitted with lock files, and there is no daemon. Over all races on a machine, as
many lanes run at once as it has processors. One lane runs whatever the load is, and each
further one starts only while the load average is under a limit, which is the number of
processors unless `--max-load` names another. The machine these examples ran on was busy with
other work, which is why the race above says `--max-load none`. Without it pirca answered:

```text
pirca: lane 2 waits. The load is 89.9, and only one lane runs while it is 16 or more. --max-load sets that limit.
```

## Checking the record

The journal is a chain of SHA-256 hashes, and every step names its layer by the hash of the
layer's manifest. `verify` reads every layer again and compares it with the journal.

`replay` runs each step again on the state it ran on and compares what it changes with what
it changed the first time. A step that comes out the same is one the record explains. A step
that differs depends on something no state holds: the clock, the network, chance. Here the
session of the race goes on with one such step.

```console
$ pirca exec 'date +%s%N > built-at.txt'
pirca: step 5 exited 0 after 15ms, wrote 1 file. /home/you/code/app is untouched.
$ pirca replay
  step  again       time  command
     1  same        20ms  ./try.sh
     5  differs     15ms  date +%s%N > built-at.txt
          built-at.txt comes out different
2 steps run again: 1 came out the same, 1 did not. Nothing was recorded.
$ pirca verify
journal  11 records, each holding the hash of the one before
         the last one hashes to e33cd8ca79eea07fa869cb06545dae2c8f5b32074c7c20079cc98548185e51cd
layers   3 of 3 whole
outputs  5 of 5 whole
Everything is as the journal recorded it.
```

## The verbs

```text
run       Run a command in the jail as one step, attached to your terminal
exec      Run a shell line as one step, where the last one left off, and record its output
race      Run a shell line in several lanes at once, and keep the first lane that passes
shell     Open a prompt where every line is a step and `:undo` takes the last one back
mcp       Serve an agent's client over the Model Context Protocol, on standard input and output
output    Print what the command of a step printed
status    Show the workspace that covers this directory and what a commit would write
diff      Show the changes as a patch
commit    Write the head's state to the real directory and end the workspace
log       List the steps behind the head
undo      Move the head back N steps (default 1)
redo      Bring back N steps that the head went back from (default 1)
goto      Point the head at any step
fork      Create a second head that shares everything so far
heads     List the heads and what runs on them
drop      Remove a head
policy    Show what commands in this workspace can see and reach
replay    Run steps again on the states they ran on, and say which change the same files
verify    Read every layer again and compare it with what the journal recorded
discard   End the workspace and drop every change
ls        List every open workspace
selftest  Try, from inside a jail on this machine, what a jail is there to refuse
```

`pirca help VERB` shows the options of one verb.

## Install

Each release has a static binary for x86-64 and one for aarch64, with its SHA-256 beside it.
The workflow that builds them runs `selftest` and a whole session with the binary it ships.

```console
$ base=https://github.com/pabloalvarez99/pirca/releases/download/v0.1.0
$ curl -LO $base/pirca-v0.1.0-x86_64-linux.tar.gz
$ curl -LO $base/pirca-v0.1.0-x86_64-linux.tar.gz.sha256
$ sha256sum -c pirca-v0.1.0-x86_64-linux.tar.gz.sha256
$ tar -xzf pirca-v0.1.0-x86_64-linux.tar.gz
$ pirca-v0.1.0-x86_64-linux/pirca selftest
```

Or build it with Cargo. There are no dependencies to fetch.

```console
$ cargo install --git https://github.com/pabloalvarez99/pirca
```

pirca needs:

- Linux 5.12 or newer. Landlock joins in from 5.19.
- A user who may create user namespaces, which is the default on most distributions.
  Ubuntu 24.04 restricts it through AppArmor, and `sudo sysctl -w
  kernel.apparmor_restrict_unprivileged_userns=0` lifts that.
- Rust 1.87 or newer, if you build it.

Its state lives in `$XDG_STATE_HOME/pirca`, which is `~/.local/state/pirca` by default, or
where `PIRCA_STORE` says. This is version 0.1.0, and the format of that store is not frozen.

## How it works

No process outlives a command. The state of a workspace is the fold of an append-only journal,
and each record holds the hash of the one before it.

```text
step 0 --- step 1 --- step 2 --- step 3    main
                 \
                  step 4                   idea
```

A step is a sealed overlay layer plus a journal record. A state is the chain of layers from
the root to a step. A head is a name that points at a state. `undo`, `redo`, `goto`, `fork`
and `race` move heads or add them. No layer is copied, and none is deleted before the
workspace closes.

One step goes like this:

1. Take the head's lock and fold the journal.
2. Build the jail: namespaces, a root on a tmpfs, the overlay of the state's layers with a
   fresh upper directory, Landlock, the seccomp filter.
3. Run the command.
4. Seal the upper directory into a layer: hash every file and write the manifest.
5. Append the record. The head now points at the new state.

`commit` works the head's state out from the layers, checks that no path it would write has
changed in the real directory since the step that last saw it, and writes. A commit that is
killed half way finishes when it is run again.

[docs/DESIGN.md](docs/DESIGN.md) records the shape that was chosen, the shapes that lost, and
every decision that only the implementation could force, each with the measurement or the
test behind it.

## Measured

All of it on one machine: a Ryzen 7 7700X with 16 threads, btrfs, Linux 7.2, a release build.
The machine was busy with other work at a load average of 55 to 90, so the least of many runs
says more than the median.

Starting `true`, 200 runs of each in turn, with the CPU time of every process counted:

| | CPU, least | Wall, least | Wall, median |
| --- | --- | --- | --- |
| `true` | 0.5 ms | 0.8 ms | 4.0 ms |
| `unshare -Urmpf --mount-proc true` | 1.6 ms | 2.3 ms | 7.3 ms |
| `bwrap` with `/usr` and `/etc` read-only, `/proc`, `/dev`, a tmpfs and one directory | 8.3 ms | 11.3 ms | 26.0 ms |
| `pirca run true` | 9.4 ms | 13.9 ms | 32.3 ms |
| `pirca exec true` | 11.8 ms | 14.9 ms | 42.6 ms |

A whole step of pirca, with its overlay, its journal record and its sealed layer, costs about
what bubblewrap costs to start a program. A large share of both figures is one system call.
`pivot_root` visits every task of the machine, 7,941 of them during this run, and a single
call was measured at 2.7 ms of CPU. bubblewrap makes two. pirca made two as well until that
measurement, and now makes one.

Other figures, each with its conditions in the design document:

- A session has no ceiling on its steps. When a state has more than 128 layers behind it the
  older ones are combined into one directory of hard links, so no mount names more than 128.
- In a session of 1,000 steps that each wrote two small files, a step used 10.5 ms of CPU at
  the least among the first hundred and 17.4 ms among the last hundred. Most of that growth
  is the journal, which every process reads once, at about 5 µs a record.
- `verify` read that whole session again with 61 ms of CPU. On layers that hold 50,000 files
  it took 0.96 s.
- `selftest`, which builds two jails, took 104 ms at best and 124 ms at the median of 30 runs.

## What it does not do

- It is not a virtual machine. A jail shares the host's kernel, and a kernel bug that a
  command can reach is a way out. The filter narrows that and does not close it.
- Nobody but its author has reviewed it. `selftest` tries the ways out that he thought of,
  and one that nobody thought of is not on its list.
- The network is all or nothing. `--net host` reaches everything the machine reaches.
- It does not limit memory or CPU time. A step has a limit on the number of its processes
  and, when asked, on how long it runs.
- Only the project directory is transactional. `/tmp` and the private home are not.
- It does not merge. `commit` applies one head and refuses when the real directory changed
  under a path it would write.
- A commit does not carry hard links, extended attributes or the holes of sparse files.
- It runs on Linux only. It was built and measured on x86-64. CI builds and tests it on
  aarch64 as well.
- It does not carry root's power into the jail. When root runs pirca, its commands reach
  what root owns and what everyone may use. Run pirca as the user who owns the files.
- No agent's own program has run under `pirca run` yet. Such a program needs the network and
  its credentials inside the jail, and the person who starts it has to name both.

The design document lists the open questions one by one.

## How it is tested

- 166 unit tests and 106 tests that run the real binary: every verb, the jail from the
  inside, the shell through a pseudo terminal, the races, and the MCP server spoken to by
  hand.
- A model test checks the property everything else depends on, against the kernel itself.
  Random commands create, change, move and delete files over several steps, with undo and
  redo in between. After the commit the real directory must be exactly what the jail showed.
  The suite runs 36 such sessions each time, and a run of 450 has passed.
- Crash tests abort pirca at five points of a commit, and tell it to stop at the moment a
  command has ended. They check what the journal says and what the next run does.
- Seeded faults make a guard fail on purpose. With binds that lost their read-only flag,
  Landlock has to stop six kinds of write. With the system call filter off, `selftest` has to
  say so.
- CI runs all of it on x86-64 and on aarch64, and then `selftest` as a user and as root. It
  also builds pirca with Rust 1.87, the oldest version the manifest allows.

## Prior art

pirca uses ideas from these projects.

- [bubblewrap](https://github.com/containers/bubblewrap) builds unprivileged sandboxes from
  namespaces. pirca's jail started from its sequence for assembling a root, and covers the
  same parts of `/proc`.
- [try](https://github.com/binpash/try) runs one command on an overlay and lets you inspect
  the result before it touches your files. pirca keeps a journaled tree of such results.
- [sandbox-runtime](https://github.com/anthropic-experimental/sandbox-runtime) restricts the
  files and the network of an agent's tools, and has the network allow-list that pirca lacks.
- [runc](https://github.com/opencontainers/runc) and the defaults Docker gives it are where
  the list of masked and read-only paths in `/proc` comes from.
- [Landlock](https://landlock.io/) is the second fence.
- git and [Jujutsu](https://github.com/jj-vcs/jj) are where heads that move over an immutable
  history come from.

## The name

A pirca is a wall of stones laid without mortar, common in the Andes. The word is Quechua.

## En español

pirca es un shell transaccional para agentes de IA. Cada comando corre en una jaula que el
kernel de Linux hace cumplir, sobre una vista de copia en escritura de un directorio. Cada
comando deja una capa que se puede leer, deshacer, bifurcar, poner a competir con otros
intentos y volver a correr. Nada toca los archivos reales hasta `pirca commit`.

Es un solo binario de 1,4 MB escrito en Rust, sin dependencias, sin demonio y sin root. Un
agente lo usa como herramientas MCP (`pirca mcp`), un script con `pirca exec --json` y una
persona con `pirca shell`. `pirca selftest` intenta desde adentro de una jaula, en tu máquina,
lo que una jaula debe rechazar. El diseño, con cada decisión y la medición o la prueba que la
respalda, está en [docs/DESIGN.md](docs/DESIGN.md), en inglés.

## License

MIT. See [LICENSE](LICENSE).
