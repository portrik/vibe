#!/usr/bin/env python3
"""Safely reproduce the shell corruption caused by a leaked Kitty keyboard mode.

Pi requests Kitty keyboard flags 7. With event reporting left enabled, Ghostty
sends an ordinary byte for a printable key press and CSI-u for its release.
This feeds those exact bytes to Bash through a private PTY; it does not alter
the real terminal.
"""

import os
import pty
import select
import signal
import time

PROMPT = b"PROMPT> "
KEYS = b"exit"
KITTY_ENABLE = b"\x1b[>7u\x1b[?u\x1b[c"
KITTY_DISABLE = b"\x1b[<u"
INPUT = b"".join(bytes((key,)) + f"\x1b[{key};1:3u".encode() for key in KEYS) + b"\r"


def read_until(fd: int, marker: bytes, timeout: float = 3) -> bytes:
    output = b""
    deadline = time.monotonic() + timeout
    while marker not in output and time.monotonic() < deadline:
        ready, _, _ = select.select([fd], [], [], 0.1)
        if ready:
            output += os.read(fd, 4096)
    return output


def main() -> None:
    pid, fd = pty.fork()
    if pid == 0:
        os.execve("/bin/bash", ["bash", "--noprofile", "--norc", "-i"], {**os.environ, "PS1": PROMPT.decode()})

    try:
        assert PROMPT in read_until(fd, PROMPT), "Bash prompt did not start"
        os.write(fd, INPUT)
        output = read_until(fd, PROMPT)
        assert b"command not found" in output, repr(output)

        print("kitty_enable_hex:", KITTY_ENABLE.hex(" "))
        print("kitty_disable_hex:", KITTY_DISABLE.hex(" "))
        print("typed_exit_hex:", INPUT.hex(" "))
        print("backspace_press_hex: 7f; release: none when report-all flag is unset")
        print("bash_output:", repr(output))
    finally:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        os.close(fd)


if __name__ == "__main__":
    main()
