# Probes

The measurements that `docs/DESIGN.md` quotes about Ctrl-C come from these scripts. They need
Python 3 and nothing else. Each one drives a program on a pseudo terminal, so it sees what a
person at a keyboard would see.

The numbers depend on how busy the machine is. The races these scripts look for are a few
hundred microseconds wide on an idle machine and much wider on a loaded one.

| Script | Question | Run it as |
| --- | --- | --- |
| `bash_exit_trap.py` | Does bash alone lose a Ctrl-C when an `EXIT` trap is set? | `python3 probes/bash_exit_trap.py 100` |
| `shell_ctrl_c.py` | Does `pirca shell` lose a Ctrl-C pressed as a line starts a program? | `python3 probes/shell_ctrl_c.py target/debug/pirca 60` |
| `early_ctrl_c.py` | Does `pirca run` lose a Ctrl-C pressed while the jail is built? | `python3 probes/early_ctrl_c.py target/debug/pirca 8` |

The two that run pirca work in a temporary directory of their own, with their own store and
home directory, and remove it when they end.
