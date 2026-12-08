"""What the probes share: a program on a pseudo terminal, and a scratch directory for pirca."""
import os
import pty
import select
import shutil
import signal
import subprocess
import tempfile
import time


class Program:
    """A program that runs on a pseudo terminal of its own, as the leader of a new session."""

    def __init__(self, argv, cwd=None, env=None):
        self.seen = b""
        self.status = None
        self.pid, self.master = pty.fork()
        if self.pid == 0:
            if cwd:
                os.chdir(cwd)
            os.execvpe(argv[0], argv, {**os.environ, **(env or {})})

    def press(self, keys):
        os.write(self.master, keys)

    def read_for(self, seconds):
        """Collects what the program prints for up to `seconds`. False once the terminal is gone."""
        ready, _, _ = select.select([self.master], [], [], seconds)
        if ready:
            try:
                self.seen += os.read(self.master, 4096)
            except OSError:
                return False
        return True

    def wait_for(self, text, seconds):
        """True once the program has printed `text`."""
        deadline = time.time() + seconds
        while text not in self.seen and time.time() < deadline:
            if not self.read_for(0.02):
                break
        return text in self.seen

    def ended(self):
        """The wait status once the program has ended, else None."""
        if self.status is None:
            done, status = os.waitpid(self.pid, os.WNOHANG)
            if done:
                self.status = status
        return self.status

    def wait_to_end(self, seconds):
        deadline = time.time() + seconds
        while time.time() < deadline:
            status = self.ended()
            if status is not None:
                return status
            self.read_for(0.02)
        return None

    def kill(self):
        """Kills the program's whole session, if the program has not ended."""
        if self.ended() is not None:
            return
        try:
            os.killpg(self.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        _, self.status = os.waitpid(self.pid, 0)

    def close(self):
        os.close(self.master)


class Scratch:
    """A directory to run pirca on, with a store and a home directory beside it."""

    def __init__(self):
        self.dir = tempfile.mkdtemp(prefix="pirca-probe-")
        for part in ("root", "store", "home"):
            os.mkdir(os.path.join(self.dir, part))
        self.root = os.path.join(self.dir, "root")
        self.env = {"PIRCA_STORE": os.path.join(self.dir, "store"), "HOME": os.path.join(self.dir, "home"), "TERM": "xterm", "NO_COLOR": "1"}

    def remove(self):
        # A jail leaves directories that nobody may enter.
        subprocess.run(["chmod", "-R", "u+rwx", self.dir], capture_output=True)
        shutil.rmtree(self.dir, ignore_errors=True)


def load():
    with open("/proc/loadavg") as file:
        return file.read().split()[0]
