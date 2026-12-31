# Security policy

pirca is a jail, so a way out of it is the most useful thing you can report. It is version 0.1.0 and nobody but its author has reviewed it: do not treat it as the only barrier against hostile code.

## Supported versions

The latest release and `main`.

## Reporting

If the repository's **Security** tab offers "Report a vulnerability", use it. If it does not, open an issue that only says you have a security report, with no details, and a private channel will be arranged.

Include the kernel version, the output of `pirca selftest`, and the smallest command that shows the problem.

## What is in scope

Anything a command in the jail can reach or change that [docs/DESIGN.md](docs/DESIGN.md) says it cannot. The limits listed in the README are known.
