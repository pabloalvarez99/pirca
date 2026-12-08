#!/usr/bin/env python3
"""Does `pirca shell` lose a Ctrl-C pressed as a line starts a program?

Opens `pirca shell` on a pseudo terminal, types `echo started; sleep 300`, and presses Ctrl-C
the moment the line prints. Counts the rounds in which the step had not ended four seconds
later.

Usage: shell_ctrl_c.py PIRCA [ROUNDS]
"""
import os
import sys

from common import Program, Scratch, load


def main():
    binary = os.path.abspath(sys.argv[1])
    rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 60
    lost = skipped = 0
    print(f"load average {load()}")
    for _ in range(rounds):
        scratch = Scratch()
        shell = Program([binary, "shell", "--root", "."], cwd=scratch.root, env=scratch.env)
        if not shell.wait_for(b"pirca:0 $ ", 60):
            skipped += 1
        else:
            shell.seen = b""
            shell.press(b"echo started; sleep 300\r")
            # The typed line is echoed with more text after the word. Only the command prints
            # the word at the end of a line.
            if not shell.wait_for(b"started\r\n", 60):
                skipped += 1
            else:
                shell.press(b"\x03")
                if not shell.wait_for(b"killed by signal 2", 4):
                    lost += 1
        shell.kill()
        shell.close()
        scratch.remove()
    print(f"Ctrl-C was lost in {lost} of {rounds - skipped} rounds ({skipped} rounds never got that far)")
    print(f"load average {load()}")


main()
