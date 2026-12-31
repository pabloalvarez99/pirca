<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/readme/header-dark.svg">
  <img alt="pirca: a transactional shell for AI agents" src="docs/readme/header-light.svg" width="100%">
</picture>

Let an AI agent run any command on your project, read what it changed, and decide afterwards whether it reaches your files.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/readme/run-dark.svg">
  <img alt="A real session: an agent command deletes every file in a jail, the real directory is untouched, a fix is reviewed as a diff and committed" src="docs/readme/run-light.svg" width="100%">
</picture>

## Try it in a minute

Linux on x86-64 (there is an [aarch64 archive](https://github.com/pabloalvarez99/pirca/releases/tag/v0.1.0) too). No root, no daemon, no container runtime.

```bash
curl -sL https://github.com/pabloalvarez99/pirca/releases/download/v0.1.0/pirca-v0.1.0-x86_64-linux.tar.gz | tar -xz
pirca=$PWD/pirca-v0.1.0-x86_64-linux/pirca
mkdir pirca-try && cd pirca-try && git init -q && echo "keep me" > notes.txt
$pirca exec 'rm notes.txt && echo hello > new.txt'
ls              # notes.txt is still there
$pirca diff     # what the command did
$pirca discard  # or: $pirca commit
```

Then `$pirca selftest` tries, from inside a jail on your machine, what a jail is there to refuse.

## What is different

A sandbox bounds what a command can reach. It does not take back what the command did inside that bound. pirca does both: every command leaves a layer that you can read, undo, fork, race against other attempts and replay.

- **The kernel enforces it.** Nothing parses the command. Namespaces, an overlay, a seccomp filter and Landlock do the work: [design](docs/DESIGN.md#what-the-kernel-enforces).
- **You can check the claim.** `selftest` ran 30 checks on the machine that made the image above, and the [release workflow](.github/workflows/release.yml) runs it with the binary it ships.
- **Tested against the real kernel.** Unit tests, tests that drive the binary, a model test that compares the committed directory with what the jail showed, and crash tests during commit: [tests/](tests/).
- **Agents use it over MCP.** `pirca mcp` gives nine tools and no `commit`: the agent works, a person decides. [How to connect it](docs/USAGE.md#for-agents).

## Limits

- It is not a virtual machine. The jail shares the host kernel, and a kernel bug is a way out.
- Nobody but its author has reviewed it.
- The network is all or nothing: a private loopback, or `--net host`.
- It does not limit memory or CPU time.
- Only the project directory is transactional. `/tmp` and the private home are not.
- `commit` does not merge, and does not carry hard links, extended attributes or sparse-file holes.
- Linux only, 5.12 or newer. Ubuntu 24.04 needs `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`.
- Version 0.1.0: the format of the store is not frozen.

## How it works

A workspace covers the enclosing git repository, or else the current directory. Its state is an append-only journal where each record holds the hash of the one before it.

```text
step 0 --- step 1 --- step 2 --- step 3    main
                 \
                  step 4                   idea
```

Each step locks a head, builds the jail over that head's layers, runs the command, seals what it wrote into a new layer and appends a record. `commit` checks that nothing it would write changed underneath, then writes. State lives in `$XDG_STATE_HOME/pirca` or where `PIRCA_STORE` says.

[Usage](docs/USAGE.md) · [Design](docs/DESIGN.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)

To build it yourself (Rust 1.87 or newer, no dependencies): `cargo install --git https://github.com/pabloalvarez99/pirca`

*En español: pirca es un shell transaccional para agentes de IA. Cada comando corre en una jaula del kernel y nada toca tus archivos hasta `pirca commit`. Una pirca es un muro andino de piedras sin mortero.*

## License

[MIT](LICENSE).
