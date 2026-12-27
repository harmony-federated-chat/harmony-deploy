#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Runs a program in a terminal of its own, for the tests: terminal.py <steps, one per line> <program> ...
see TEXT     waits until the screen has it
read TEXT    the same, without another width, for what only writes lines
type TEXT    types it; \\r is Enter, \\t is Tab
wait FILE TEXT  waits until the file has the text
hangup       the terminal goes away
signal N     sends the signal
end          waits until the program has ended; says "ended <status>"
restored     fails unless the terminal shows what is typed, a line at a time, as before
Prints the last screen, and fails when something does not come in time.
"""
import fcntl, os, pty, re, select, signal, struct, sys, termios, time
steps, program = sys.argv[1].splitlines(), sys.argv[2:]
pid, screen = pty.fork()
if pid == 0:
    os.environ["TERM"] = "xterm"
    os.execv(program[0], program)
shown, wide, ended = "", 100, None
def size():
    """Another width makes it draw everything again."""
    global wide
    wide = 201 - wide
    fcntl.ioctl(screen, termios.TIOCSWINSZ, struct.pack("HHHH", 40, wide, 0, 0))
def read():
    global shown
    while select.select([screen], [], [], 0.05)[0]:
        try: got = os.read(screen, 65536)
        except OSError: return
        if not got: return
        shown = (shown + got.decode(errors="replace"))[-60000:]
def text(): return re.sub(r"\s+", " ", re.sub(r"\x1b\[[0-9;?]*[@-~]", " ", shown))
def has_ended():
    global ended
    if ended is None:
        done, status = os.waitpid(pid, os.WNOHANG)
        if done: ended = os.waitstatus_to_exitcode(status)
    return ended is not None
def until(what, done, seconds=20):
    end = time.time() + seconds
    while not done():
        if time.time() > end:
            if not has_ended(): os.kill(pid, signal.SIGKILL)
            sys.exit(f"timeout: {what}\n{text()[-3000:]}")
size()
for step in steps:
    what, _, rest = step.partition(" ")
    if what == "see":
        def there():
            size(); time.sleep(0.2); read()
            return rest in text() or has_ended() and rest in text()
        until(step, there)
    elif what == "read":
        def there():
            read()
            return rest in text() or has_ended() and rest in text()
        until(step, there)
    elif what == "type":
        time.sleep(0.4)  # the last size has to be taken in first
        shown = ""
        os.write(screen, rest.encode().decode("unicode_escape").encode())
        time.sleep(0.4)
    elif what == "wait":
        file, _, part = rest.partition(" ")
        def there():
            read()
            return os.path.exists(file) and part in open(file).read()
        until(step, there)
    elif what == "hangup": os.close(screen); screen = None
    elif what == "signal": os.kill(pid, int(rest))
    elif what == "restored":
        modes = termios.tcgetattr(screen)[3]
        if modes & (termios.ECHO | termios.ICANON) != termios.ECHO | termios.ICANON:
            sys.exit(f"the terminal is not as before\n{text()[-3000:]}")
    elif what == "end":
        def there():
            if screen is not None: read()
            time.sleep(0.05)
            return has_ended()
        until(step, there)
        if screen is not None: read()
        print("ended", ended)
print(text()[-3000:])
