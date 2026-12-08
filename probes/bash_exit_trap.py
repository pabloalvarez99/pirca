#!/usr/bin/env python3
"""Does bash alone lose a Ctrl-C when an `EXIT` trap is set?

Runs a line in bash on a pseudo terminal, with no pirca involved, and presses Ctrl-C the moment
the line prints its first word. That is while bash starts `sleep`. Counts the rounds in which
bash was still running three seconds later, once without an `EXIT` trap and once with one.

Usage: bash_exit_trap.py [ROUNDS]
"""
import sys

from common import Program, load

LINE = 'eval "echo started; sleep 300"'


def lost(script, rounds):
    count = 0
    for _ in range(rounds):
        bash = Program(["bash", "-c", script])
        if bash.wait_for(b"started", 30):
            bash.press(b"\x03")
            if bash.wait_to_end(3) is None:
                count += 1
        bash.kill()
        bash.close()
    return count


def main():
    rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 100
    print(f"load average {load()}")
    # Something has to follow the line, or bash replaces itself with `sleep` and starts nothing.
    print(f"without an EXIT trap: Ctrl-C was lost in {lost(LINE + '; true', rounds)} of {rounds} rounds")
    print(f"with an EXIT trap:    Ctrl-C was lost in {lost('trap true EXIT; ' + LINE, rounds)} of {rounds} rounds")
    print(f"load average {load()}")


main()
