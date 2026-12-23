#!/usr/bin/env python3
"""scripts/update.sh, rollback.sh and updater.sh, for real: a site in Docker is
updated from a local registry with releases signed by a throwaway key, undone,
broken on purpose, and killed at every step. After each undo it must be exactly
what it was. Nothing is published, and no signature leaves this machine.

Everything lives in a temporary folder under its own Docker project name and is
removed at the end. Needs Docker, bash and git:
    python3 tests/update_undo.py [undo | failures | kills | website | install]
"""
import functools
import http.cookiejar
import http.server
import json
import os
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PW = "correct horse battery staple"
PROJECT = "filehost-update-test-" + secrets.token_hex(3)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


PORT, REGISTRY_PORT, WEB_PORT = free_port(), free_port(), free_port()
BASE = f"http://127.0.0.1:{PORT}"
REGISTRY = f"127.0.0.1:{REGISTRY_PORT}/test"
# On a disk: /tmp may be in memory, and each snapshot takes about 200 MB.
WORK = f"/var/tmp/{PROJECT}"
SITE = os.path.join(WORK, "site")
WEB = os.path.join(WORK, "web")
KEYS = os.path.join(WORK, "keys")
SNAPSHOTS = os.path.join(SITE, "data/snapshots")
ENV = {**os.environ, "FILEHOST_TEST_RELEASES": f"http://127.0.0.1:{WEB_PORT}",
       "FILEHOST_TEST_COSIGN_KEY": os.path.join(KEYS, "cosign.pub")}
STARTED = time.time()


def source(name, path):
    return re.search(name, open(os.path.join(REPO, path)).read()).group(0)


DB_IMAGE = source(r"mariadb:11\S+", "docker-compose.yml")
COSIGN = source(r"ghcr\.io/sigstore/cosign\S+", "scripts/lib/release.sh")
REGISTRY_IMAGE = "registry:3@sha256:5632e29d4a6e320ed59c1a137df0eb5180f5902d27f737f7ff0e337b5c4efa04"


def step(what):
    print(f"[{time.time() - STARTED:5.0f}s] {what}", flush=True)


def check(ok, what):
    if not ok:
        raise AssertionError(what)
    print("  ok:", what, flush=True)


def run(*cmd, ok=True, stdin="", cwd=None, **env):
    r = subprocess.run(cmd, cwd=cwd or SITE, env={**ENV, **env}, input=stdin, text=True, errors="backslashreplace",
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=900)
    if ok is not None and (r.returncode == 0) != ok:
        raise AssertionError(f"{' '.join(cmd)}: exit {r.returncode}\n{r.stdout}")
    return r.stdout


def killed_at(point, *cmd):
    r = subprocess.run(cmd, cwd=SITE, env={**ENV, "FILEHOST_TEST_KILL_AT": point}, stdin=subprocess.DEVNULL,
                       text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=300)
    if r.returncode != -9:
        raise AssertionError(f"{' '.join(cmd)}: not killed at {point}: exit {r.returncode}\n{r.stdout}")


def root(command):
    """Stored files belong to the container user; Docker can read them."""
    return run("docker", "run", "--rm", "--network", "none", "-v", f"{WORK}:/w", "--entrypoint", "bash",
               DB_IMAGE, "-euc", command)


def sql(query):
    return run("docker", "compose", "exec", "-T", "mariadb", "sh", "-c",
               'MYSQL_PWD="$MARIADB_ROOT_PASSWORD" mariadb -uroot -N "$MARIADB_DATABASE" -e "$1"', "sh", query)


class Browser:
    def __init__(self):
        jar = http.cookiejar.CookieJar()
        self.open = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar)).open
        self.url = ""

    def get(self, path, data=None, headers=None):
        req = urllib.request.Request(BASE + path, data, {"Origin": BASE, **(headers or {})})
        try:
            with self.open(req, timeout=30) as r:
                self.url = r.url
                return r.status, r.read()
        except urllib.error.HTTPError as e:
            self.url = e.url
            return e.code, e.read()

    def post(self, form_page, path, **fields):
        csrf = re.search(rb'name="csrf" value="([^"]+)"', self.get(form_page)[1]).group(1).decode()
        status, body = self.get(path, urllib.parse.urlencode({"csrf": csrf, **fields}).encode())
        check(status == 200, f"POST {path}")
        return body.decode()

    def upload(self, release, name, data):
        page = f"/admin/releases/{release}/files"
        csrf = re.search(rb'name="csrf" value="([^"]+)"', self.get(page)[1]).group(1)
        body = (b'--B\r\nContent-Disposition: form-data; name="csrf"\r\n\r\n' + csrf
                + b'\r\n--B\r\nContent-Disposition: form-data; name="file"; filename="' + name.encode()
                + b'"\r\nContent-Type: application/octet-stream\r\n\r\n' + data + b"\r\n--B--\r\n")
        status, _ = self.get(f"/admin/releases/{release}/upload", body,
                             {"Content-Type": "multipart/form-data; boundary=B"})
        check(status == 200, f"uploaded {name}")


def fingerprint():
    """Everything that an undo must bring back, except who is signed in and the log."""
    dump = run("docker", "compose", "exec", "-T", "mariadb", "sh", "-c",
               'MYSQL_PWD="$MARIADB_ROOT_PASSWORD" mariadb-dump -uroot --skip-dump-date --order-by-primary '
               '--ignore-table="$MARIADB_DATABASE.sessions" --ignore-table="$MARIADB_DATABASE.audit_log" '
               '--ignore-table="$MARIADB_DATABASE.sign_in_failures" "$MARIADB_DATABASE"')
    files = root("cd /w/site && find . -path ./data/snapshots -prune -o -path ./data/updates -prune -o "
                 "-printf '%y %m %U:%G %p %l\\n' | sort; "
                 "find . -path ./data/snapshots -prune -o -path ./data/updates -prune -o -type f -print0 "
                 "| sort -z | xargs -0 sha256sum; "
                 "find data/storage data/incoming -type f -printf '%p %T@\\n' | sort")
    image = run("docker", "image", "inspect", "-f", "{{.Id}}", f"{PROJECT}-app:latest")
    return {"database": dump, "files": files, "image": image}


def same(a, b, what):
    for part in a:
        if a[part] != b[part]:
            old, new = a[part].splitlines(), b[part].splitlines()
            print("\n".join([f"- {x[:300]}" for x in old if x not in new][:15]
                            + [f"+ {x[:300]}" for x in new if x not in old][:15]))
            raise AssertionError(f"{what}: {part} differs")
    print("  ok:", what, flush=True)


def copy_repo(to):
    files = subprocess.run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
                           cwd=REPO, check=True, stdout=subprocess.PIPE, text=True).stdout
    for f in filter(None, files.split("\0")):
        if os.path.isfile(os.path.join(REPO, f)):
            os.makedirs(os.path.dirname(os.path.join(to, f)), exist_ok=True)
            shutil.copy2(os.path.join(REPO, f), os.path.join(to, f))


def edit(path, change):
    with open(path) as f:
        text = f.read()
    new = change(text)
    assert new != text, path
    with open(path, "w") as f:
        f.write(new)


def publish(version, dockerfile, change=lambda tree: None):
    """Makes a release the way .github/workflows/release.yml does, but local."""
    tree = os.path.join(WORK, "tree-" + version)
    copy_repo(tree)
    edit(os.path.join(tree, "Cargo.toml"), lambda t: re.sub(r'(?m)^version = ".*"', f'version = "{version}"', t, count=1))
    change(tree)
    git = ("git", "-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false")
    for cmd in (("init", "-q"), ("add", "-A"), ("commit", "-q", "-m", version)):
        run(*git, *cmd, cwd=tree)
    run("docker", "build", "-q", "-t", f"{REGISTRY}:{version}", "-", stdin=dockerfile, cwd=WORK)
    run("docker", "push", "-q", f"{REGISTRY}:{version}", cwd=WORK)
    ref = run("docker", "image", "inspect", "-f", "{{index .RepoDigests 0}}", f"{REGISTRY}:{version}", cwd=WORK).strip()
    out = os.path.join(WEB, "v" + version)
    os.makedirs(out)
    run("scripts/release.sh", "files", version, out, cwd=tree)
    run("scripts/release.sh", "image", version, out, ref, cwd=tree)
    sign(out)


def cosign(folder, *args):
    return run("docker", "run", "--rm", "--network", "none", "--user", f"{os.getuid()}:{os.getgid()}",
               "--tmpfs", "/tmp:mode=1777", "-e", "HOME=/tmp", "-e", "COSIGN_PASSWORD=", "-v", f"{KEYS}:/keys",
               "-v", f"{folder}:/out", "-w", "/keys", COSIGN, *args, cwd=WORK)


def sign(out, key="cosign.key"):
    cosign(out, "sign-blob", "--yes", "--key", key, "--signing-config", "none.json",
           "--bundle", "/out/SHA256SUMS.txt.sigstore.json", "/out/SHA256SUMS.txt")


def latest(version):
    with open(os.path.join(WEB, "latest"), "w") as f:
        json.dump({"tag_name": "v" + version}, f)


def snapshots():
    return re.findall(r"^  (\d{8}-\d{6}-v\S+)", run("scripts/rollback.sh", "list"), re.M)


def version():
    return re.search(r'(?m)^version = "(.*)"', open(os.path.join(SITE, "Cargo.toml")).read()).group(1)


class Site:
    """A filled site, the releases it can be updated to, and what it was."""


def serve():
    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *args):
            pass
    web = http.server.ThreadingHTTPServer(("127.0.0.1", WEB_PORT), functools.partial(Quiet, directory=WEB))
    threading.Thread(target=web.serve_forever, daemon=True).start()
    return web


def setup():
    for d in (WEB, KEYS):
        os.mkdir(d)
    os.mkdir(SITE)
    copy_repo(SITE)
    lines = {
        "MARIADB_ROOT_PASSWORD": secrets.token_hex(16), "MARIADB_DATABASE": "filehost",
        "MARIADB_USER": "filehost", "MARIADB_PASSWORD": secrets.token_hex(16),
        "SITE_NAME": "'Update $Test'", "SITE_TAGLINE": "", "COMPOSE_PROJECT_NAME": PROJECT,
        "HTTP_PORT": PORT, "APP_HTTP_BIND": "127.0.0.1", "PUBLIC_URL": BASE, "COOKIE_SECURE": "false",
        "COMPOSE_PROFILES": "", "DOWNLOAD_BASE_URL": "", "EXTERNAL_MIRRORS_ENABLED": "false",
        "UPDATE_CHECK_HOURLY": "false", "APP_IMAGE_SOURCE": "build", "UPDATER_SERVICE": "false",
        "UPDATE_START_TIMEOUT_SECS": 20, "STORAGE_MIN_FREE_BYTES": "100M", "IMPORT_MIN_AGE_SECS": 0,
    }
    env_file = os.path.join(SITE, ".env")
    with open(env_file, "w") as f:
        f.writelines(f"{k}={v}\n" for k, v in lines.items())
    os.chmod(env_file, 0o600)

    step("install a site and fill it")
    run("./install.sh")
    run("docker", "compose", "up", "-d", "--wait", "app")
    here = version()
    admin = Browser()
    admin.post("/setup", "/setup", username="admin", password=PW, password_confirm=PW)
    admin.post("/admin/projects", "/admin/projects", name="Tüül 日本", slug="tool")
    admin.post("/admin/projects/1/releases", "/admin/projects/1/releases", version="v1")
    data = secrets.token_bytes(300_000)
    admin.upload(1, "a.bin", data)
    admin.upload(1, "b.bin", b"second")
    admin.post("/admin/releases/1/files", "/admin/releases/1/publish", action="publish")
    root("mkdir -p '/w/site/data/incoming/new\nfolder' && echo waiting > '/w/site/data/incoming/new\nfolder/x y.iso' && ln -s nowhere /w/site/data/incoming/link")

    def downloads_work():
        b = Browser()
        return b.get("/p/tool/v1/a.bin") == (200, data) and b.get("/p/tool/v1/b.bin") == (200, b"second")

    check(downloads_work(), "files download")

    step("make releases")
    run("docker", "run", "-d", "--name", f"{PROJECT}-registry", "-p", f"127.0.0.1:{REGISTRY_PORT}:5000", REGISTRY_IMAGE)
    cosign(KEYS, "generate-key-pair")
    cosign(KEYS, "generate-key-pair", "--output-key-prefix", "stranger")
    cosign(KEYS, "signing-config", "create", "--out", "none.json")
    web = serve()
    app = f"FROM {PROJECT}-app:latest\n"

    def new_files(tree):
        with open(os.path.join(tree, "docs/NEW.md"), "w") as f:
            f.write("new\n")
        os.remove(os.path.join(tree, "docs/VERIFYING.md"))
        edit(os.path.join(tree, "install.sh"), lambda t: t.replace(
            "ensure_default SNAPSHOT_KEEP 3\n", "ensure_default SNAPSHOT_KEEP 3\nensure_default BRAND_NEW_SETTING yes\n"))

    publish("9.0.1", app + "LABEL v=1\n", new_files)
    # Changes the database, then fails.
    broken = (f'FROM {DB_IMAGE}\nENTRYPOINT ["bash", "-c", "'
              'u=${DATABASE_URL#mysql://}; p=${u#*:}; p=${p%%@*}; '
              'mariadb -hmariadb -ufilehost -p$p filehost -e \'DROP TABLE recovery_codes, user_recovery_codes, sessions; '
              'UPDATE projects SET name=1; CREATE TABLE half_done (id INT)\'; '
              'mariadb -hmariadb -ufilehost -p$p filehost -e \'UPDATE projects SET name=1; CREATE TABLE IF NOT EXISTS half_done (id INT)\'; exit 1"]\n')
    publish("9.0.2", broken)
    publish("9.0.3", f'FROM {DB_IMAGE}\nENTRYPOINT ["sleep", "infinity"]\n')
    latest("9.0.1")

    site = Site()
    site.before, site.admin, site.here, site.env_file = fingerprint(), admin, here, env_file
    site.web, site.downloads_work = web, downloads_work
    return site


def update_and_undo(site):
    before, admin, here, env_file = site.before, site.admin, site.here, site.env_file
    downloads_work = site.downloads_work
    step("refusals change nothing")
    check("9.0.1 is available" in run("scripts/update.sh", "check"), "finds the new version")

    def refused(message, *args, **env):
        out = run("scripts/update.sh", "apply", *args, "--yes", ok=False, **env)
        check(message in out, f"refused: {message}")

    refused("not newer", here)
    refused("not newer", "0.0.9")
    refused("Does that release exist", "9.9.9")
    out = run("scripts/update.sh", "apply", ok=False, stdin="no\n")
    check("Nothing was changed" in out, "asks first")
    bad = os.path.join(WEB, "v9.0.1")
    good = os.path.join(WORK, "good")
    shutil.copytree(bad, good)

    def tampered(message, change):
        change()
        refused(message, "9.0.1")
        shutil.rmtree(bad)
        shutil.copytree(good, bad)

    def swap_image():
        edit(os.path.join(bad, "abyssal-archives-9.0.1-image.txt"), lambda t: t.replace("sha256:", "sha256:0")[:-2] + "\n")

    def swap_all():
        run("scripts/release.sh", "image", "9.0.1", bad, REGISTRY + "@sha256:" + "0" * 64)

    tampered("do not match their signed checksums", swap_image)
    tampered("SIGNATURE OF VERSION 9.0.1 IS NOT VALID", swap_all)
    tampered("SIGNATURE OF VERSION 9.0.1 IS NOT VALID", lambda: sign(bad, "stranger.key"))
    tampered("Could not download", lambda: os.remove(os.path.join(bad, "SHA256SUMS.txt.sigstore.json")))
    edit(env_file, lambda t: t.replace("STORAGE_MIN_FREE_BYTES=100M", "STORAGE_MIN_FREE_BYTES=900T"))
    refused("Not enough free space", "9.0.1")
    edit(env_file, lambda t: t.replace("STORAGE_MIN_FREE_BYTES=900T", "STORAGE_MIN_FREE_BYTES=100M"))
    sql("INSERT INTO import_batches (id, release_id, source) VALUES (99, 1, 'cli')")
    sql("INSERT INTO import_items (batch_id, path, size_bytes) VALUES (99, 'x', 1)")
    refused("An import is running", "9.0.1")
    sql("DELETE FROM import_batches WHERE id = 99; ALTER TABLE import_batches AUTO_INCREMENT = 1; "
        "ALTER TABLE import_items AUTO_INCREMENT = 1")
    same(before, fingerprint(), "nothing changed")
    check(not snapshots() and admin.get("/admin")[0] == 200, "and the site kept running")

    step("update")
    out = run("scripts/update.sh", "apply", stdin="update\n")
    check(version() == "9.0.1" and "Updated to 9.0.1" in out, "new version")
    check(os.path.isfile(os.path.join(SITE, "docs/NEW.md"))
          and not os.path.exists(os.path.join(SITE, "docs/VERIFYING.md")), "program files replaced")
    env_now = open(env_file).read()
    check("BRAND_NEW_SETTING=yes" in env_now and "APP_IMAGE_SOURCE=release" in env_now, "new settings added")
    first = snapshots()[0]
    check(first.endswith("-v" + here), "snapshot listed")
    check(admin.get("/admin")[0] == 200 and "/login" not in admin.url and downloads_work(), "everyone stays signed in")
    label = run("docker", "inspect", "-f", '{{index .Config.Labels "v"}}', f"{PROJECT}-app").strip()
    check(label == "1", "the signed image runs")
    check(oct(os.stat(SNAPSHOTS).st_mode)[-3:] == "700", "snapshots are private")
    links = root("find /w/site/data/storage -type f -size +200k -printf '%n\\n'").split()
    check(links == ["2"], "stored files take no extra space")
    with open(os.path.join(SITE, "docs/NEW.md"), "a") as f:
        f.write("changed here\n")
    refused("changed here", "9.0.2")
    with open(os.path.join(SITE, "docs/NEW.md"), "w") as f:
        f.write("new\n")

    step("keep using it, then undo")
    admin.post("/admin/projects", "/admin/projects", name="Later", slug="later")
    admin.upload(1, "later.bin", b"later")
    admin.post("/admin/releases/1/files", "/admin/files/1/delete", confirm="yes", typed="a.bin")
    root("rm /w/site/data/incoming/link; echo changed > '/w/site/data/incoming/new\nfolder/x y.iso'; echo n > /w/site/data/incoming/n")
    sql("INSERT INTO site_settings (`key`, `value`) VALUES ('r2.account_id', 'acc'), ('r2.bucket', 'bkt')")
    sql("INSERT INTO r2_objects (file_id, target, object_key, size_bytes, status) VALUES "
        "(2, 'acc/default/bkt', 'tool/v1/b.bin', 6, 'uploaded')")
    later = fingerprint()
    out = run("scripts/rollback.sh", "undo", ok=False, stdin="no\n")
    check("1 projects" in out and "2 projects" in out and "Nothing was changed" in out, "asks first, with counts")
    same(later, fingerprint(), "nothing changed")
    out = run("scripts/rollback.sh", "undo", stdin="undo\n")
    check(sql("SELECT object_key FROM r2_deletions") == "tool/v1/b.bin\n", "R2: the newer copy is to be deleted")
    sql("DELETE FROM r2_deletions")
    same(before, fingerprint(), "exactly as before the update")
    check(downloads_work() and Browser().get("/p/later")[0] == 404, "the site shows it")
    admin.get("/admin")
    check(admin.url.endswith("/login"), "everyone is signed out")
    aside = re.search(r"take this undo back: scripts/rollback\.sh undo (\S+)", out).group(1)

    step("undo the undo, with the app and the database broken and no internet")
    run("docker", "compose", "stop")
    run("docker", "run", "--rm", "-v", f"{PROJECT}_db_data:/v", "--entrypoint", "rm", DB_IMAGE, "/v/ibdata1")
    site.web.shutdown()
    site.web.server_close()
    run("docker", "stop", f"{PROJECT}-registry")
    run("scripts/rollback.sh", "undo", aside, "--yes", http_proxy="http://127.0.0.1:1", https_proxy="http://127.0.0.1:1")
    now = fingerprint()
    # What the site knew about R2 could not be read from a broken database.
    sql("DELETE FROM r2_deletions")
    for f in ("files", "image"):
        check(now[f] == later[f], f"{f} are as before the undo")
    check(Browser().get("/p/later")[0] == 200, "the site shows it")
    run("scripts/rollback.sh", "undo", first, "--yes")
    sql("DELETE FROM r2_deletions")
    same(before, fingerprint(), "and back again, also from an old snapshot")
    run("docker", "start", f"{PROJECT}-registry")
    serve()


def failures(site):
    before, admin = site.before, site.admin
    step("versions that do not work undo themselves")
    for bad_version in ("9.0.2", "9.0.3"):
        out = run("scripts/update.sh", "apply", bad_version, "--yes", ok=False)
        if "as before" not in out:
            raise AssertionError(out)
        same(before, fingerprint(), "exactly as before")
        check(admin.get("/admin")[0] == 200 and "/login" not in admin.url, "still signed in")


def kills(site):
    before, downloads_work = site.before, site.downloads_work
    step("killed at every step")
    for at in ("snapshot", "copied", "switch", "start"):
        killed_at(at, "scripts/update.sh", "apply", "9.0.1", "--yes")
        if at == "switch":
            # Killed again while the snapshot is being put back.
            killed_at("files", "scripts/rollback.sh", "resume")
        out = run("scripts/rollback.sh", "resume")
        if at == "start":
            check(version() == "9.0.1" and downloads_work(), "start: the update is finished")
        else:
            same(before, fingerprint(), f"{at}: as before the update")
    newest = snapshots()[0]
    updated = fingerprint()
    for at in ("snapshot", "switch", "files", "start"):
        killed_at(at, "scripts/rollback.sh", "undo", newest, "--yes")
        run("scripts/rollback.sh", "resume")
        if at == "snapshot":
            same(updated, fingerprint(), "undo, snapshot: as before the undo")
        else:
            sql("DELETE FROM r2_deletions")
            same(before, fingerprint(), f"undo, {at}: the undo is finished")


def website(site):
    before, here = site.before, site.here
    run("scripts/update.sh", "apply", "--yes")
    run("scripts/rollback.sh", "undo", "--yes")
    step("requests from the website")
    fake = os.path.join(WORK, "bin")
    units = os.path.join(WORK, "units")
    os.mkdir(fake)
    os.mkdir(units)
    for name, script in (("sudo", f'args=(); for a in "$@"; do args+=("${{a/\\/etc\\/systemd\\/system/{units}}}"); done; "${{args[@]}}"'),
                         ("systemctl", "exit 0")):
        with open(os.path.join(fake, name), "w") as f:
            f.write("#!/bin/bash\n" + script + "\n")
        os.chmod(os.path.join(fake, name), 0o755)
    run("scripts/updater.sh", "install", PATH=fake + ":" + os.environ["PATH"])
    made = sorted(os.listdir(units))
    check(made == [f"filehost-updater-{PROJECT}.path", f"filehost-updater-{PROJECT}.service"], "systemd units written")
    if shutil.which("systemd-analyze"):
        run("systemd-analyze", "verify", *(os.path.join(units, u) for u in made))
        check(True, "systemd accepts them")
    admin = Browser()
    admin.post("/login", "/login", username="admin", password=PW)
    request = os.path.join(SITE, "data/updates/request/request")

    def leave(text):
        # As the app would, which may be taken over: it is not trusted.
        root(f"rm -rf /w/site/data/updates/request/request; {text}; chown -h 10001:10001 /w/site/data/updates/request/request")

    path = "/w/site/data/updates/request/request"
    for what, command in (
            ("a shell command", f"echo 'update 9.0.1;touch /tmp/x' > {path}"), ("an older version", f"echo 'update 0.0.1' > {path}"),
            ("an unknown snapshot", f"echo 'undo ../../x' > {path}"), ("something else", f"echo rm > {path}"),
            ("a link", f"ln -s /w/site/.env {path}"), ("a pipe", f"mkfifo {path}"), ("a folder", f"mkdir -p {path}/x")):
        leave(command)
        run("scripts/updater.sh", "run", ok=None)
        check(not os.path.lexists(request), f"{what} is refused and removed")
    same(before, fingerprint(), "nothing changed")
    snapshot = snapshots()[0]
    admin.post(f"/admin/update/confirm/undo/{snapshot}", f"/admin/update/confirm/undo/{snapshot}", password=PW)
    check(open(request).read() == f"undo {snapshot}\n", "the page asks the host")
    run("scripts/updater.sh", "run")
    check(not os.path.exists(request), "the host did it")
    admin.post("/login", "/login", username="admin", password=PW)
    check(f"as saved in {snapshot}" in admin.get("/admin/update")[1].decode(), "the page shows the result")
    leave(f"echo snapshot > {path}")
    run("scripts/updater.sh", "run")
    keep = snapshots()
    check(3 <= len(keep) <= 4, f"old snapshots are deleted ({len(keep)} left)")
    check(any(json.load(open(os.path.join(SITE, "data/updates/status/status.json")))["snapshots"][i]["kind"] == "update"
              for i in range(len(keep))), "but not the last one from an update")
    left = root("ls -A /w/site/data/snapshots | grep -v '^[.]state$' | wc -l; ls -A /w/site/data").split()
    check(int(left[0]) == len(keep) and not any(x.startswith(".") for x in left[1:]), "nothing is left behind")


def install(site):
    step("a new install from the prebuilt image")
    run("docker", "compose", "down", "-v")
    env_text = open(site.env_file).read()
    root("find /w/site -mindepth 1 -delete")
    run("cp", "-a", os.path.join(WORK, "tree-9.0.1") + "/.", SITE, cwd=WORK)
    for key in ("APP_IMAGE_SOURCE", "UPDATE_CHECK_HOURLY", "UPDATER_SERVICE", "SNAPSHOT_KEEP"):
        env_text = re.sub(rf"(?m)^{key}=.*\n", "", env_text)
    with open(site.env_file, "w") as f:
        f.write(env_text + "APP_IMAGE_SOURCE=release\n")
    label = ("docker", "inspect", "-f", '{{index .Config.Labels "v"}}', f"{PROJECT}-app")

    # This checkout is not the tagged release: build it (from a quick Dockerfile).
    git = ("git", "-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false")
    with open(os.path.join(SITE, "Dockerfile"), "w") as f:
        f.write(f"FROM {REGISTRY}:9.0.1\nLABEL v=built\n")
    run(*git, "commit", "-q", "-a", "-m", "local work")
    # Docker's own builder, as on a server: CI's runs in a container, which cannot reach a registry on 127.0.0.1.
    out = run("./install.sh", stdin="y\nn\n", BUILDX_BUILDER="default")
    check("not exactly a released version" in out and run(*label).strip() == "built", "other files are built, not replaced")
    env_text = open(site.env_file).read()
    check("UPDATE_CHECK_HOURLY=true" in env_text and "UPDATER_SERVICE=false" in env_text, "answers are kept")
    run("git", "reset", "-q", "--hard", "HEAD~1")
    run("git", "tag", "v9.0.1")
    out = run("./install.sh")
    check("Downloading version 9.0.1" in out, "the release is downloaded")
    run("docker", "compose", "up", "-d", "--wait", "app")
    check(run(*label).strip() == "1" and Browser().get("/setup")[0] == 200, "and runs")

    # A bad signature stops the install; it does not fall back to anything.
    run("docker", "compose", "down")
    run("docker", "image", "rm", f"{PROJECT}-app:latest")
    sign(os.path.join(WEB, "v9.0.1"), "stranger.key")
    out = run("./install.sh", ok=False)
    check("SIGNATURE OF VERSION 9.0.1 IS NOT VALID" in out and "Stopping here" in out, "a foreign signature stops it")
    check(not run("docker", "compose", "ps", "-q").strip(), "nothing was started")


PARTS = {"undo": update_and_undo, "failures": failures, "kills": kills, "website": website, "install": install}


def side_by_side():
    """Each part has a site of its own, so they can run at the same time."""
    logs = {p: tempfile.TemporaryFile("w+") for p in PARTS}
    parts = {p: subprocess.Popen([sys.executable, __file__, p], stdout=logs[p], stderr=subprocess.STDOUT) for p in PARTS}
    failed = 0
    for name, p in parts.items():
        failed |= p.wait() != 0
        logs[name].seek(0)
        print(f"=== {name}: exit {p.returncode}\n{logs[name].read()}", flush=True)
    return failed


if len(sys.argv) != 2:
    sys.exit(int(side_by_side()))
os.mkdir(WORK, 0o700)
try:
    PARTS[sys.argv[1]](setup())
    print(f"{sys.argv[1]} passed in {time.time() - STARTED:.0f}s")
except BaseException:
    if os.path.isfile(os.path.join(SITE, ".env")):
        print(run("docker", "compose", "ps", "-a", ok=None), run("docker", "compose", "logs", "--tail", "8", ok=None), file=sys.stderr)
    raise
finally:
    if os.path.isfile(os.path.join(SITE, ".env")):
        run("docker", "compose", "down", "-v", "--rmi", "local", ok=None)
    run("docker", "rm", "-f", "-v", f"{PROJECT}-registry", ok=None, cwd=WORK)
    images = run("docker", "image", "ls", "--format", "{{.Repository}}:{{.Tag}}", ok=None, cwd=WORK).split()
    mine = [i for i in images if i.startswith((f"{PROJECT}-", REGISTRY + ":"))]
    if mine:
        run("docker", "image", "rm", *mine, ok=None, cwd=WORK)
    root("find /w -mindepth 1 -delete")
    shutil.rmtree(WORK, ignore_errors=True)
