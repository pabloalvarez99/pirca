# Probes

The measurements that `docs/DESIGN.md` quotes about Ctrl-C come from the first three scripts.
They need Python 3 and nothing else. Each one drives a program on a pseudo terminal, so it sees what a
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

## The MCP server and the reference clients

Two more scripts let the reference client libraries of the Model Context Protocol talk to
`pirca mcp`. Each library checks every answer of the server against its own schemas, which
the tests in `tests/mcp.rs` cannot do, because they speak the protocol by hand. Both scripts
print one line per check and exit with status 1 if any check fails.

| Script | Client | Run it as |
| --- | --- | --- |
| `mcp_client.py` | The Python SDK, the `mcp` package | `python3 probes/mcp_client.py target/debug/pirca` |
| `mcp_client.mjs` | The TypeScript SDK, `@modelcontextprotocol/sdk` | `node probes/mcp_client.mjs target/debug/pirca node_modules/@modelcontextprotocol/sdk` |

The second script takes a running call back through an abort signal, which is how an agent
built on that SDK stops a command.

## An agent with no other tools

`claude_code_mcp.sh` gives Claude Code a small project whose test fails, and no tools except
the ones `pirca mcp` serves. The agent's own settings, hooks and memory are left out, and no
session is saved. The script prints every tool call the agent made and what pirca answered,
then what the real directory holds before a commit, the diff, and the test run for real after
`pirca commit`.

```console
$ probes/claude_code_mcp.sh target/release/pirca haiku
```

It needs the `claude` program, signed in, and it spends tokens. The run that the top-level
README quotes was Claude Code 2.1.339 with Claude Haiku 5.5: two calls to `exec`, one to see
the failure and both files, one to rewrite `calc.py` and run the test.
