#!/usr/bin/env -S python3 -S -E
# SPDX-FileCopyrightText: 2026 Harmony contributors
# SPDX-License-Identifier: AGPL-3.0-or-later
"""A stand-in for docker or podman, for tests/ops.rs. Its state is in $FAKE:

log         what it was asked
stack       the folder the containers were made from; no file: no containers
created     when the containers were made, in seconds since 1970
more-volumes  volumes besides the ones in volumes/ (one per line)
says        what Harmony writes when it starts
slow        a call that contains this text takes three seconds
stopped     services that do not run (one per line)
db          the "database": one line, `<schema> <content>`. A stack's own is in data/postgres/db
images      `<name> <id> <digest or -> <highest schema it knows, or "broken">`
private     images whose registry wants a login
hangs       a call that contains this text takes a minute
shell       variables that compose got from the shell
fails       a call that contains this text fails
runs-gone   the image of the running Harmony is not in the list any more
removes-stage  a folder whose new version vanishes when the stack stops
kill        a number: harmony-deploy is killed (-9) at that call from now
closed      "yes" while the stack runs with the settings of a trial
room        "<size> <free>" of the disk with the data
locked      the data of Pocket ID looks as if another one uses it, the first time
silent      Harmony does not say that it has set up Pocket ID
trial       the settings of the last trial
ends        a new version that is ready, and then ends
started     how often something was started
by-hand     before a call that contains this text, somebody starts the server and writes " +hand" in
            it; with a second line, they stop it again
late-stop   the engine goes on with a `stop` whose client is gone
says        the last words in every log
info        which engine it is
volumes/    the volumes
Scripts in containers really run, with the mounts' paths put in.
"""
import os, re, shutil, signal, subprocess, sys, time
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
if read("kill").strip():
    left = int(read("kill")) - 1
    write("kill", str(left) if left > 0 else "")
    if left <= 0: os.kill(os.getppid(), signal.SIGKILL); sys.exit(1)
fails = read("fails").strip()
if fails and fails in line: die(f"told to fail; the secret is {os.environ.get('POSTGRES_PASSWORD', '')}")
once = read("fails-once").strip()
if once and once in line: write("fails-once", ""); die("told to fail once")
hangs = read("hangs").strip()
if hangs and hangs in line: time.sleep(60)
slow = read("slow").strip()
if slow and slow in line: time.sleep(3)
stack = read("stack").strip()
by_hand = read("by-hand").splitlines()
if by_hand and by_hand[0] in line:
    write("by-hand", "")
    subprocess.run([sys.argv[0], "compose", "up", "-d"], cwd=stack, check=True)
SERVICES = {"c1": "postgres", "c2": "harmony", "c3": "pocket-id", "c4": "caddy"}
def volume(name): return path("volumes/" + name)
def data_of(folder, store):
    """Where the stack in `folder` has its data."""
    compose = open(f"{folder}/compose.yaml").read()
    if f"{store}-data:/" in compose:
        return volume(re.search(r"^name: (.*)$", compose, re.M).group(1).strip('"') + f"_{store}-data")
    return f"{folder}/data/{store}"
if by_hand and by_hand[0] in line:
    with open(data_of(stack, "postgres") + "/db", "a") as f: f.write(" +hand")
    if by_hand[1:]: subprocess.run([sys.argv[0], "stop", "c2", "c3"], check=True)
def started(): write("started", str(int(read("started") or 0) + 1))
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
        m = re.match(r"--mount=type=(bind|volume),source=(.*?),target=(.*?)(,readonly)?$", a)
        if m: found[m.group(3)] = m.group(2) if m.group(1) == "bind" else volume(m.group(2))
        if a == "--volumes-from":
            found["/var/lib/harmony"] = data_of(stack, "harmony"); found["/app/data"] = data_of(stack, "pocket-id"); found["/var/lib/postgresql/data"] = data_of(stack, "postgres")
    return found
def container(name): return path("container-" + name)
def of_stack():
    """Whether `ps` asks for the stack that is there: its `name:`, where compose.yaml says one."""
    wanted = re.search(r"label=com.docker.compose.project=(\S+)", line)
    try: name = re.search(r"^name: (.*)$", open(f"{stack}/compose.yaml").read(), re.M)
    except FileNotFoundError: return True
    return not wanted or not name or name.group(1).strip('"') == wanted.group(1)
if args[0] == "ps":
    if stack and of_stack():
        for id, service in SERVICES.items():
            state = "exited" if service in read("stopped").split() else "running"
            print(f"{id}|{state}|{service}|{stack}")
elif args[0] == "inspect": print(read("created") or 0)
elif args[0] == "container":
    if args[-1] in SERVICES:
        if ".Config.Env" in line:
            if read("closed"): print({"c2": "HARMONY_LISTEN=127.0.0.1:8080", "c3": "PORT=14711"}.get(args[-1], ""))
            print(read("variables-" + args[-1])); sys.exit(0)
        if "StartedAt" in line: print(time.time() if read("ends") and read("closed") else "then " + read("started")); sys.exit(0)
        i = image(read("runs").strip() or env_image()) if args[-1] == "c2" else None
        if read("runs-gone") and args[-1] == "c2" and "{{.Config.Image}}" in line: print("sha256:gone|sha256:gone")
        elif "{{.Config.Image}}" in line: print(f"{i[0]}|{i[1]}" if i else "other:1|sha256:other")
        else: print("running 0 healthy")
    else: print(open(container(args[-1]) + ".state").read())
elif args[0] == "image":
    if args[1] == "inspect" and args[-1] == "sha256:other": print("" if "RepoDigests" in line else "sha256:other")
    else:
        i = image(args[-1]) or (["x", "sha256:pg", "-", "0"] if re.search("postgres|pocket|other", args[-1]) else None)
        if not i or (read("missing") and read("missing") in args[-1]): die("no such image")
        if "RepoDigests" in line: print(i[0].rsplit(":", 1)[0] + "@" + i[2] if i[2] != "-" else "")
        else: print(i[1])
elif args[0] == "pull":
    if "gone" in args[-1]: die("not found")
    if args[-1] in read("private").split(): die("Error response from daemon: denied")
    new = read("newer")  # what the registry has now
    if new:
        write("images", "".join(l + "\n" for l in read("images").splitlines()).replace(args[-1] + " ", args[-1].rsplit(":", 1)[0] + ":old ") + new)
        write("newer", "")
elif args[0] == "exec":
    rest = [a for a in args[1:] if a != "-i"]
    where = rest[0]
    data = data_of(stack, "postgres") if where in SERVICES else open(container(where)).read()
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
    else:
        data = ""
        if read("locked"):
            write("locked", ""); state = "exited 1 unhealthy"
            open(container(name) + ".logs", "w").write("there's already one instance of Pocket ID running")
    open(container(name), "w").write(data); open(container(name) + ".state", "w").write(state)
elif args[0] == "run" and "df --output=size,avail" in line and read("room"): print(read("room"))
elif args[0] == "run":
    script = args[args.index("-c") + 1:]
    m = mounts()
    def real(a):
        for to, source in m.items():
            if a == to or a.startswith(to + "/"): return source + a[len(to):]
        return a
    sys.exit(subprocess.run(["sh", "-c", script[0].replace("/tmp/copy", path("copy")), *map(real, script[1:])]).returncode)
elif args[0] == "info": print(read("info") or "one")
elif args[0] == "logs":
    sys.stderr.write(read("says"))
    file = container(args[-1]) + ".logs"
    sys.stderr.write(open(file).read() if os.path.exists(file) else read("harmony-says"))
elif args[0] == "volume":
    os.makedirs(path("volumes"), exist_ok=True)
    if args[1] == "ls": print("\n".join(os.listdir(path("volumes")) + read("more-volumes").split()))
    elif args[1] == "create": os.makedirs(volume(args[-1]), exist_ok=True)
    else: shutil.rmtree(volume(args[-1]))
elif args[0] == "compose":
    cwd = os.getcwd()
    if not os.path.exists("compose.yaml"): die("no configuration file provided: not found")
    if "HARMONY_DEPLOY_WAS_CUT_OFF" in open("compose.yaml").read(): die("required variable HARMONY_DEPLOY_WAS_CUT_OFF is missing a value")
    write("shell", " ".join(k for k in os.environ if k in ("HARMONY_IMAGE", "COMPOSE_FILE", "COMPOSE_PROJECT_NAME")))
    if "down" in args:
        away = read("removes-stage")
        if away:  # the new folder is gone when it should go into its place
            import glob
            for d in glob.glob(away + ".new-*"): shutil.rmtree(d)
        if os.path.exists(path("stack")): os.remove(path("stack"))
    elif "up" in args:
        stack = cwd; write("stack", cwd); write("stopped", ""); write("runs", env_image())
        for d in ("postgres", "harmony", "pocket-id"):
            at = data_of(cwd, d)
            if "/volumes/" in at and not os.path.isdir(at): os.makedirs(at)
            if not os.path.isdir(at): die(f"data/{d} is missing")
        write("closed", "yes" if "trial" in line else "")
        started()
        at = data_of(cwd, "postgres")
        if not os.path.exists(f"{at}/db"): write("empty-server", "yes"); open(f"{at}/db", "w").write("0 empty")
        why = migrate(at, image(env_image()))
        write("harmony-says", why or ("" if read("silent") else "identity provider setup done (configured)"))
        if "trial" in line: write("trial", open(".harmony-deploy-trial.yaml").read())
        if not why and "trial" not in line and read("fails-open"): why = "x"
        write("health", "bad" if why else "")
        if why: die("dependency failed to start")
elif args[0] == "rm":
    if any(a in SERVICES for a in args) and os.path.exists(path("stack")): os.remove(path("stack"))
elif args[0] == "stop":
    stopped = [SERVICES[a] for a in args[1:] if a in SERVICES]
    if stopped and read("late-stop"):
        if os.fork() == 0:
            os.setsid(); os.closerange(0, 3); time.sleep(1); write("stopped", "\n".join(stopped)); os._exit(0)
        time.sleep(1.5)
    elif stopped: write("stopped", "\n".join(stopped))
elif args[0] == "start":
    write("stopped", ""); started()
