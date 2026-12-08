#!/usr/bin/env python3
"""Does `pirca run` lose a Ctrl-C pressed while the jail is being built?

Starts `pirca run -- sleep 987` on a pseudo terminal and presses Ctrl-C as soon as pirca has a
child process. That child is the jail's init, and at that moment it is still mounting the
jail. Says how each round ended.

Usage: early_ctrl_c.py PIRCA [ROUNDS]
"""
import os
import sys
import time

from common import Program, Scratch, load


def main():
    binary = os.path.abspath(sys.argv[1])
    rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 8
    lost = 0
    print(f"load average {load()}")
    for round_ in range(1, rounds + 1):
        scratch = Scratch()
        run = Program([binary, "run", "--root", ".", "--", "sleep", "987"], cwd=scratch.root, env=scratch.env)
        children = f"/proc/{run.pid}/task/{run.pid}/children"
        pressed = None
        deadline = time.time() + 60
        while pressed is None and time.time() < deadline and run.ended() is None:
            try:
                with open(children) as file:
                    if file.read().strip():
                        run.press(b"\x03")
                        pressed = time.time()
            except OSError:
                pass
        if pressed is None:
            print(f"round {round_}: the jail never appeared")
        else:
            status = run.wait_to_end(15)
            if status is None:
                lost += 1
                print(f"round {round_}: still running 15 s later, so the key was lost")
            else:
                how = f"signal {status & 0x7f}" if status & 0x7f else f"status {status >> 8}"
                print(f"round {round_}: ended {time.time() - pressed:.2f} s after the key, with {how}")
        run.kill()
        run.close()
        scratch.remove()
    print(f"Ctrl-C was lost in {lost} of {rounds} rounds")
    print(f"load average {load()}")


main()
