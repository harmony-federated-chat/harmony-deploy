#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
"""A stand-in for docker or podman, for tests/ops.rs. Its state is in $FAKE:

log         what it was asked
stack       the folder the containers were made from; no file: no containers
created     when the containers were made, in seconds since 1970
volumes     the names of the volumes (one per line)
says        what Harmony writes when it starts
slow        a call that contains this text takes three seconds
stopped     services that do not run (one per line)
db          the "database": one line, `<schema> <content>`. A stack's own is in data/postgres/db
images      `<name> <id> <digest or -> <highest schema it knows, or "broken">`
private     images whose registry wants a login
hangs       a call that contains this text takes a minute
fails       a call that contains this text fails
removes-stage  a folder whose new version vanishes when the stack stops
Scripts in containers really run, with the mounts' paths put in.
"""
import os, re, subprocess, sys, time
home = os.environ["FAKE"]
args = sys.argv[1:]
line = " ".join(args)
def path(name): return os.path.join(home, name)
def read(name):
    try: return open(path(name)).read()
    except FileNotFoundError: return ""
def write(name, text): open(path(name), "w").write(text)
def die(text): sys.stderr.write(text + "\n"); sys.exit(1)
with open(path("log"), "a") as f: f.write(line.replace("\n", " ") + "\n")
fails = read("fails").strip()
if fails and fails in line: die(f"told to fail; the secret is {os.environ.get('POSTGRES_PASSWORD', '')}")
hangs = read("hangs").strip()
if hangs and hangs in line: time.sleep(60)
slow = read("slow").strip()
if slow and slow in line: time.sleep(3)
stack = read("stack").strip()
SERVICES = {"c1": "postgres", "c2": "harmony", "c3": "pocket-id", "c4": "caddy"}
def images(): return [l.split() for l in read("images").splitlines() if l.strip()]
def image(name):
    for i in images():
        if name in (i[0], i[1]): return i
        if "@" in name and i[2] == name.split("@")[1]: return i
def env_image():
    m = re.search(r"^HARMONY_IMAGE=(.*)$", open(f"{stack}/.env").read(), re.M)
    return m.group(1)
def migrate(data, harmony):
    """What starting Harmony does with a database. None, or why it does not start."""
    if not harmony: return "no such image"
    if harmony[3] == "broken": return "exec: harmony-server: not found"
    schema, content = open(f"{data}/db").read().split(" ", 1)
    if int(schema) > int(harmony[3]):
        return f"migrations: migration {schema} was previously applied but is missing in the resolved migrations"
    open(f"{data}/db", "w").write(f"{harmony[3]} {content}")
def mounts():
    found = {}
    for i, a in enumerate(args):
        m = re.match(r"--mount=type=bind,source=(.*?),target=(.*?)(,readonly)?$", a)
        if m: found[m.group(2)] = m.group(1)
        if a == "--volumes-from":
            found["/var/lib/harmony"] = f"{stack}/data/harmony"; found["/app/data"] = f"{stack}/data/pocket-id"
    return found
def container(name): return path("container-" + name)
if args[0] == "ps":
    if stack:
        for id, service in SERVICES.items():
            state = "exited" if service in read("stopped").split() else "running"
            print(f"{id}|{state}|{service}|{stack}")
elif args[0] == "inspect": print(read("created") or 0)
elif args[0] == "volume": sys.stdout.write(read("volumes"))
elif args[0] == "container":
    if args[-1] in SERVICES:
        i = image(read("runs").strip() or env_image()) if args[-1] == "c2" else None
        if "{{.Config.Image}}" in line: print(f"{i[0]}|{i[1]}" if i else "other:1|sha256:other")
        else: print("running 0 healthy")
    else: print(open(container(args[-1]) + ".state").read())
elif args[0] == "image":
    if args[1] == "inspect" and args[-1] == "sha256:other": print("" if "RepoDigests" in line else "sha256:other")
    else:
        i = image(args[-1]) or (["x", "sha256:pg", "-", "0"] if re.search("postgres|pocket|other", args[-1]) else None)
        if not i: die("no such image")
        if "RepoDigests" in line: print(i[0].rsplit(":", 1)[0] + "@" + i[2] if i[2] != "-" else "")
        else: print(i[1])
elif args[0] == "pull":
    if args[-1] in read("private").split(): die("Error response from daemon: denied")
    new = read("newer")  # what the registry has now
    if new:
        write("images", "".join(l + "\n" for l in read("images").splitlines()).replace(args[-1] + " ", args[-1].rsplit(":", 1)[0] + ":old ") + new)
        write("newer", "")
elif args[0] == "exec":
    rest = [a for a in args[1:] if a != "-i"]
    where = rest[0]
    data = f"{stack}/data/postgres" if where in SERVICES else open(container(where)).read()
    if rest[1] == "psql":
        if "pg_database_size" in line: print(5000)
        else: print(open(f"{data}/db").read().split(" ")[0])
    elif rest[1] == "pg_dump": sys.stdout.write("PGDMP " + open(f"{data}/db").read())
    elif rest[1] == "pg_restore":
        dump = sys.stdin.read()
        if not dump.startswith("PGDMP "): die("not a dump")
        if "/dev/null" not in rest: open(f"{data}/db", "w").write(dump[6:])
    elif where in SERVICES:
        if read("health"): sys.exit(1)
    elif not open(container(where) + ".state").read().startswith("running"): sys.exit(1)
elif args[0] == "run" and "-d" in args:
    name = args[args.index("--name") + 1]
    m = mounts()
    state = "running 0 healthy"
    if "/var/lib/postgresql/data" in m:
        data = m["/var/lib/postgresql/data"]; open(f"{data}/db", "w").write("0 empty")
    elif "/var/lib/harmony" in m:
        data = open(container(args[args.index("--network") + 1].split(":")[1])).read()
        used = next(i for a in args if (i := image(a)))
        why = migrate(data, used)
        if why: state = "exited 1 unhealthy"; open(container(name) + ".logs", "w").write(why)
    else: data = ""
    open(container(name), "w").write(data); open(container(name) + ".state", "w").write(state)
elif args[0] == "run":
    script = args[args.index("-c") + 1:]
    m = mounts()
    def real(a):
        for to, source in m.items():
            if a == to or a.startswith(to + "/"): return source + a[len(to):]
        return a
    sys.exit(subprocess.run(["sh", "-c", script[0], *map(real, script[1:])]).returncode)
elif args[0] == "logs":
    file = container(args[-1]) + ".logs"
    sys.stderr.write(open(file).read() if os.path.exists(file) else read("harmony-says"))
elif args[0] == "compose":
    cwd = os.getcwd()
    if "down" in args:
        away = read("removes-stage")
        if away:  # the new folder is gone when it should go into its place
            import glob, shutil
            for d in glob.glob(away + ".new-*"): shutil.rmtree(d)
        if os.path.exists(path("stack")): os.remove(path("stack"))
    elif "up" in args:
        stack = cwd; write("stack", cwd); write("stopped", ""); write("runs", env_image())
        for d in ("postgres", "harmony", "pocket-id"):
            if not os.path.isdir(f"{cwd}/data/{d}"): die(f"data/{d} is missing")
        why = migrate(f"{cwd}/data/postgres", image(env_image()))
        write("harmony-says", why or read("says"))
        if not why and "trial" not in line and read("fails-open"): why = "x"
        write("health", "bad" if why else "")
        if why: die("dependency failed to start")
elif args[0] == "stop":
    write("stopped", "\n".join(SERVICES.get(a, "") for a in args[1:]))
elif args[0] == "start":
    write("stopped", "")
