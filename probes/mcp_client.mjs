#!/usr/bin/env node
// Talks to `pirca mcp` with the reference TypeScript client of the Model Context Protocol,
// the one most agents are built on. It checks every answer of the server against its own
// schemas, and it is the client that takes a running call back when its signal aborts.
//
//     node probes/mcp_client.mjs target/debug/pirca node_modules/@modelcontextprotocol/sdk
//
// The second argument is the directory of the installed SDK package.
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const [pirca, sdk] = process.argv.slice(2);
if (!pirca || !sdk) {
  console.error("usage: node probes/mcp_client.mjs PIRCA SDK_DIRECTORY");
  process.exit(2);
}
const { Client } = await import(resolve(sdk, "dist/esm/client/index.js"));
const { StdioClientTransport } = await import(resolve(sdk, "dist/esm/client/stdio.js"));

const scratch = mkdtempSync(join(tmpdir(), "pirca-probe-"));
const root = join(scratch, "root");
for (const part of ["root", "store", "home"]) mkdirSync(join(scratch, part));
writeFileSync(join(root, "notes.txt"), "first\n");

const checks = [];
const check = (name, passed, detail) => checks.push({ name, passed, detail });
const textOf = (result) => result.content.filter((block) => block.type === "text").map((block) => block.text).join("");
const lastLine = (text) => text.trimEnd().split("\n").pop();

const transport = new StdioClientTransport({
  command: resolve(pirca),
  // The machine may be busy, and a busy machine runs the lanes of a race one at a time.
  args: ["mcp", "--root", root, "--max-load", "none"],
  env: { PIRCA_STORE: join(scratch, "store"), HOME: join(scratch, "home") },
  cwd: root,
  stderr: "ignore",
});
const client = new Client({ name: "pirca-probe", version: "0" });
try {
  await client.connect(transport);
  const server = client.getServerVersion();
  check("the handshake", server.name === "pirca" && Boolean(client.getInstructions()), `${server.name} ${server.version}`);

  const { tools } = await client.listTools();
  const names = tools.map((tool) => tool.name);
  check("the list of tools", names.join(" ") === "exec race undo redo goto status diff log output", names.join(", "));

  const ran = await client.callTool({ name: "exec", arguments: { command: "echo second >> notes.txt; cat notes.txt" } });
  const real = readFileSync(join(root, "notes.txt"), "utf8");
  check("a command is a step", !ran.isError && textOf(ran).startsWith("first\nsecond\n") && real === "first\n", lastLine(textOf(ran)));

  // The client takes a running call back. The command has to stop, and the server must
  // send nothing for it and go on.
  const started = Date.now();
  const stop = new AbortController();
  const slow = client.callTool({ name: "exec", arguments: { command: "echo kept > kept.txt; sleep 300" } }, undefined, { signal: stop.signal });
  setTimeout(() => stop.abort("the probe pressed stop"), 1500);
  const outcome = await slow.then(() => "answered", (error) => `rejected: ${error?.message ?? error}`);
  const log = textOf(await client.callTool({ name: "log", arguments: {} }));
  const seconds = (Date.now() - started) / 1000;
  check("a call that is taken back", outcome.startsWith("rejected") && log.includes("interrupted by signal 2") && seconds < 60, `${outcome}; the next call was answered ${seconds.toFixed(1)} s after the first began`);

  // Two lanes at once. The second is done long before the first, and the first is stopped.
  const raced = await client.callTool({ name: "race", arguments: { commands: ["sleep 300; echo slow > how.txt", "echo fast > how.txt"], judge: "test -s how.txt" } });
  const kept = textOf(await client.callTool({ name: "exec", arguments: { command: "cat how.txt" } }));
  check("a race keeps the first lane that passes", !raced.isError && textOf(raced).includes("lane 2 won") && kept.startsWith("fast\n"), lastLine(textOf(raced)));

  // A race is taken back as a command is, and every lane stops.
  const racing = Date.now();
  const halt = new AbortController();
  const lanes = client.callTool({ name: "race", arguments: { commands: ["sleep 300", "sleep 300", "sleep 300"] } }, undefined, { signal: halt.signal });
  setTimeout(() => halt.abort("the probe pressed stop"), 1500);
  const ended = await lanes.then(() => "answered", (error) => `rejected: ${error?.message ?? error}`);
  const all = textOf(await client.callTool({ name: "log", arguments: { all: true } }));
  const stopped = all.split("\n").filter((line) => line.trimEnd().endsWith("  sleep 300") && line.includes("interrupted by signal 15")).length;
  check("a race that is taken back", ended.startsWith("rejected") && stopped === 3 && Date.now() - racing < 60000, `${ended}; ${stopped} of 3 lanes recorded that they were stopped, ${((Date.now() - racing) / 1000).toFixed(1)} s after the race began`);

  const wrong = await client.callTool({ name: "goto", arguments: {} });
  check("arguments that are wrong", wrong.isError === true && textOf(wrong).includes("needs the argument `step`"), textOf(wrong).trim());

  const missing = await client.callTool({ name: "rm", arguments: {} }).then(() => "answered", (error) => `${error.code} ${error.message}`);
  check("a tool that is not there", missing.startsWith("-32602"), missing);

  const closing = Date.now();
  await client.close();
  check("closing", Date.now() - closing < 5000, `the server left ${Date.now() - closing} ms after the client closed its end`);
} finally {
  await client.close().catch(() => {});
  // A jail leaves directories that nobody may enter.
  try {
    execFileSync("chmod", ["-R", "u+rwx", scratch]);
  } catch {}
  rmSync(scratch, { recursive: true, force: true });
}

for (const { name, passed, detail } of checks) console.log(`${passed ? "ok  " : "FAIL"}  ${name}: ${detail}`);
process.exit(checks.length > 0 && checks.every((entry) => entry.passed) ? 0 : 1);
