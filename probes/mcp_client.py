#!/usr/bin/env python3
"""Talks to `pirca mcp` with the reference client of the Model Context Protocol.

The tests in `tests/mcp.rs` speak the protocol by hand. This script lets the official Python
SDK do it, which checks every answer of the server against the SDK's own model of the
protocol. It needs the `mcp` package.

    python3 probes/mcp_client.py target/debug/pirca
"""
import asyncio
import os
import sys

from mcp import ClientSession, McpError, StdioServerParameters
from mcp.client.stdio import stdio_client

from common import Scratch


def text_of(result):
    return "".join(block.text for block in result.content if block.type == "text")


async def session_with(pirca, scratch, checks):
    with open(os.path.join(scratch.root, "notes.txt"), "w") as file:
        file.write("first\n")
    # The machine may be busy, and a busy machine runs the lanes of a race one at a time.
    server = StdioServerParameters(command=os.path.abspath(pirca), args=["mcp", "--root", scratch.root, "--max-load", "none"], env=scratch.env, cwd=scratch.root)
    async with stdio_client(server) as (read, write):
        async with ClientSession(read, write) as session:
            hello = await session.initialize()
            checks.append(("the handshake", hello.serverInfo.name == "pirca" and bool(hello.instructions), f"{hello.serverInfo.name} {hello.serverInfo.version}, protocol {hello.protocolVersion}"))

            tools = (await session.list_tools()).tools
            names = [tool.name for tool in tools]
            checks.append(("the list of tools", names == ["exec", "race", "undo", "redo", "goto", "status", "diff", "log", "output"], ", ".join(names)))
            hints = tools[0].annotations
            checks.append(("what `exec` can change", hints is not None and hints.destructiveHint is False and hints.openWorldHint is False, str(hints)))

            ran = await session.call_tool("exec", {"command": "echo second >> notes.txt; cat notes.txt"})
            with open(os.path.join(scratch.root, "notes.txt")) as file:
                real = file.read()
            checks.append(("a command is a step", not ran.isError and text_of(ran).startswith("first\nsecond\n") and real == "first\n", text_of(ran).splitlines()[-1]))

            # A ping has to be answered while a command runs.
            slow = asyncio.create_task(session.call_tool("exec", {"command": "sleep 2; echo slept"}))
            await asyncio.sleep(0.5)
            try:
                await asyncio.wait_for(session.send_ping(), timeout=1.0)
                answered = not slow.done()
            except asyncio.TimeoutError:
                answered = False
            checks.append(("a ping while a command runs", answered and text_of(await slow).startswith("slept\n"), "answered before the command ended" if answered else "not answered in time"))

            failed = await session.call_tool("exec", {"command": "echo broken >&2; exit 3"})
            checks.append(("a command that fails", failed.isError is True and "exited 3" in text_of(failed), text_of(failed).splitlines()[-1]))

            undone = await session.call_tool("undo", {"steps": 3})
            checks.append(("undo", not undone.isError and "to step 0" in text_of(undone), text_of(undone).strip()))

            # Two lanes at once. The second is done long before the first, and the first is stopped.
            raced = await session.call_tool("race", {"commands": ["sleep 300; echo slow > how.txt", "echo fast > how.txt"], "judge": "test -s how.txt"})
            kept = await session.call_tool("exec", {"command": "cat how.txt"})
            checks.append(("a race keeps the first lane that passes", not raced.isError and "lane 2 won" in text_of(raced) and text_of(kept).startswith("fast\n"), text_of(raced).splitlines()[-1]))

            wrong = await session.call_tool("goto", {})
            checks.append(("arguments that are wrong", wrong.isError is True and "needs the argument `step`" in text_of(wrong), text_of(wrong).strip()))

            try:
                await session.call_tool("rm", {})
                checks.append(("a tool that is not there", False, "the call was answered"))
            except McpError as error:
                checks.append(("a tool that is not there", error.error.code == -32602, f"{error.error.code} {error.error.message}"))


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    scratch = Scratch()
    checks = []
    try:
        asyncio.run(session_with(sys.argv[1], scratch, checks))
    finally:
        scratch.remove()
    for name, passed, detail in checks:
        print(f"{'ok  ' if passed else 'FAIL'}  {name}: {detail}")
    sys.exit(0 if checks and all(passed for _, passed, _ in checks) else 1)


if __name__ == "__main__":
    main()
