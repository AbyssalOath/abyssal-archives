#!/usr/bin/env python3
"""scripts/backup.sh and scripts/restore.sh, for real: a site in Docker is
backed up, changed, restored, put back, broken on purpose, and finally moved to
an "empty machine" (its containers, volumes and folder are gone).

Everything lives in a temporary folder under its own Docker project name and is
removed at the end. Needs Docker, bash and gpg:  python3 tests/backup_restore.py
"""
import base64
import hashlib
import hmac
import http.cookiejar
import os
import re
import secrets
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PW = "correct horse battery staple"
PROJECT = "filehost-restore-test-" + secrets.token_hex(3)
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    PORT = s.getsockname()[1]
BASE = f"http://127.0.0.1:{PORT}"
WORK = tempfile.mkdtemp(prefix="filehost-restore-")
SITE = os.path.join(WORK, "site")
ENV = {**os.environ, "BACKUP_DIR": os.path.join(WORK, "backups"), "GNUPGHOME": os.path.join(WORK, "gnupg")}
for name in ("BACKUP_AGE_RECIPIENT", "BACKUP_GPG_RECIPIENT", "BACKUP_AGE_IDENTITY"):
    ENV.pop(name, None)
STARTED = time.time()


def step(what):
    print(f"[{time.time() - STARTED:5.0f}s] {what}", flush=True)


def check(ok, what):
    if not ok:
        raise AssertionError(what)
    print("  ok:", what, flush=True)


def run(*cmd, ok=True, stdin="", **env):
    """Runs a command in the site folder; returns its output."""
    r = subprocess.run(cmd, cwd=SITE, env={**ENV, **env}, input=stdin, text=True, errors="backslashreplace",
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=900)
    if ok is not None and (r.returncode == 0) != ok:
        raise AssertionError(f"{' '.join(cmd)}: exit {r.returncode}\n{r.stdout}")
    return r.stdout


def sql(query):
    return run("docker", "compose", "exec", "-T", "mariadb", "sh", "-c",
               'MYSQL_PWD="$MARIADB_ROOT_PASSWORD" mariadb -uroot -N "$MARIADB_DATABASE" -e "$1"', "sh", query)


class Browser:
    def __init__(self):
        jar = http.cookiejar.CookieJar()
        self.open = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar)).open
        self.url = ""

    def get(self, path, data=None, headers=None):
        """Returns (status, body); follows redirects."""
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

    def release(self, project, version):
        self.post(f"/admin/projects/{project}/releases", f"/admin/projects/{project}/releases", version=version)
        return int(re.search(r"/releases/(\d+)/", self.url).group(1))


def totp(key, offset):
    raw = base64.b32decode(key + "=" * (-len(key) % 8))
    mac = hmac.new(raw, struct.pack(">Q", int(time.time()) // 30 + offset), hashlib.sha1).digest()
    at = mac[-1] & 15
    return f"{(struct.unpack('>I', mac[at:at + 4])[0] & 0x7FFFFFFF) % 1000000:06}"


def copy_repo():
    files = subprocess.run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
                           cwd=REPO, check=True, stdout=subprocess.PIPE, text=True).stdout
    for f in filter(None, files.split("\0")):
        if os.path.isfile(os.path.join(REPO, f)):
            os.makedirs(os.path.dirname(os.path.join(SITE, f)), exist_ok=True)
            shutil.copy2(os.path.join(REPO, f), os.path.join(SITE, f))


def as_root(command):
    """Stored files belong to the container user; Docker can touch them."""
    image = re.search(r"mariadb:11\S+", open(os.path.join(REPO, "docker-compose.yml")).read()).group(0)
    subprocess.run(["docker", "run", "--rm", "--network", "none", "-v", f"{WORK}:/w",
                    "--entrypoint", "sh", image, "-ec", command], check=True)


def backup(**env):
    out = run("scripts/backup.sh", **env)
    return re.search(r"scripts/restore\.sh (\S+)", out).group(1)


def state():
    """What must be identical after a restore."""
    tables = ("users projects releases files recovery_codes user_passkeys project_old_names "
              "release_old_names _sqlx_migrations")
    existing = set(sql("SHOW TABLES").split())
    return "".join(sql(f"SELECT * FROM {t} ORDER BY 1, 2") for t in tables.split() if t in existing)


def main():
    copy_repo()
    os.mkdir(ENV["GNUPGHOME"], 0o700)
    lines = {
        "MARIADB_ROOT_PASSWORD": secrets.token_hex(16), "MARIADB_DATABASE": "filehost",
        "MARIADB_USER": "filehost", "MARIADB_PASSWORD": secrets.token_hex(16),
        "SITE_NAME": "'Restore $Test'", "SITE_TAGLINE": "", "COMPOSE_PROJECT_NAME": PROJECT,
        "HTTP_PORT": PORT, "APP_HTTP_BIND": "127.0.0.1", "PUBLIC_URL": BASE, "COOKIE_SECURE": "false",
        "COMPOSE_PROFILES": "", "DOWNLOAD_BASE_URL": "", "EXTERNAL_MIRRORS_ENABLED": "false",
        "TOTP_ENABLED": "true",
    }
    env_file = os.path.join(SITE, ".env")
    with open(env_file, "w") as f:
        f.writelines(f"{k}={v}\n" for k, v in lines.items())
    os.chmod(env_file, 0o600)

    step("install a site and fill it")
    run("./install.sh")
    run("docker", "compose", "up", "-d", "--wait", "app")
    admin = Browser()
    admin.post("/setup", "/setup", username="admin", password=PW, password_confirm=PW)
    page = admin.post("/admin/2fa", "/admin/2fa/setup", password=PW)
    key = re.search(r'<code class="hash">([A-Z2-7]{32})</code>', page).group(1)
    csrf = re.search(r'name="csrf" value="([^"]+)"', page).group(1)
    status, _ = admin.get("/admin/2fa/confirm",
                          urllib.parse.urlencode({"csrf": csrf, "code": totp(key, 0)}).encode())
    check(status == 200, "authenticator app added")
    admin.post("/admin/projects", "/admin/projects", name="Tüül 日本", slug="tool", description_md="it's \\ \"quoted\"")
    v1 = admin.release(1, "v1")
    data = secrets.token_bytes(300_000)
    admin.upload(v1, "a.bin", data)
    admin.upload(v1, "b.bin", b"second")
    admin.post(f"/admin/releases/{v1}/files", f"/admin/releases/{v1}/publish", action="publish")
    admin.release(1, "v2-draft")

    def downloads_work():
        return all(Browser().get(p) == (200, d) for p, d in
                   (("/p/tool/v1/a.bin", data), ("/p/tool/v1/b.bin", b"second")))

    check(downloads_work(), "files download")

    # Bookkeeping of an R2 bucket, without the secret: nothing is ever sent.
    sql("INSERT INTO site_settings (`key`, `value`) VALUES ('r2.account_id', 'acc'), ('r2.bucket', 'bkt')")
    sql("INSERT INTO r2_objects (file_id, target, object_key, size_bytes, status) VALUES "
        "(1, 'acc/default/bkt', 'tool/v1/a.bin', 300000, 'uploaded')")

    step("back it up, then keep using it")
    before = state()
    first = backup()
    check(oct(os.stat(os.path.join(ENV["BACKUP_DIR"], f"db-{first}.sql")).st_mode)[-3:] == "600", "backup is private")
    check(first in run("scripts/restore.sh"), "listed")
    admin.post("/admin/projects", "/admin/projects", name="Later", slug="later")
    admin.upload(v1, "later.bin", b"later")
    sql("INSERT INTO r2_objects (file_id, target, object_key, size_bytes, status) VALUES "
        "(3, 'acc/default/bkt', 'tool/v1/later.bin', 5, 'uploaded')")
    sql("CREATE TABLE from_a_newer_version (id INT)")
    later = state()
    check(later != before, "the site changed")

    step("refusals change nothing")
    out = run("scripts/restore.sh", first, ok=False, stdin="no\n")
    check("Nothing was changed" in out and "1 projects" in out and "2 projects" in out, "asks first, with counts")
    bad = os.path.join(WORK, "bad")

    def damaged(change, message):
        shutil.rmtree(bad, ignore_errors=True)
        os.mkdir(bad)
        for part in (f"db-{first}.sql", f"config-{first}.tar.gz", f"backup-{first}.sha256"):
            shutil.copy(os.path.join(ENV["BACKUP_DIR"], part), bad)
        dump = os.path.join(bad, f"db-{first}.sql")
        with open(dump, "rb") as f:
            content = change(f.read())
        with open(dump, "wb") as f:
            f.write(content)
        if message != "checksums":
            os.remove(os.path.join(bad, f"backup-{first}.sha256"))
        out = run("scripts/restore.sh", dump, "--yes", ok=False)
        check(message in out, f"refused: {message}")

    damaged(lambda d: d.replace(b"second", b"zecond").replace(b"tool", b"fool"), "checksums")
    damaged(lambda d: d[:len(d) // 2], "cut off")
    damaged(lambda d: d.replace(b"CREATE TABLE `users`", b"CREATE TABEL `users`"), "cannot read")
    damaged(lambda d: b"USE mysql;\n" + d, "names its own database")
    damaged(lambda d: d.replace(b"-- Dump completed", b"INSERT INTO _sqlx_migrations VALUES "
                                b"(9999,'x',NOW(),1,'',1);\n-- Dump completed"), "newer version")
    check(state() == later and Browser().get("/p/later")[0] == 200, "the site was not touched")
    check("restore_check" not in sql("SHOW DATABASES"), "no leftovers")

    step("a restore that fails halfway is undone")
    # Loads fine, but the app cannot update it: a migration is recorded wrong.
    env_before = open(env_file).read()
    shutil.rmtree(bad)
    os.mkdir(bad)
    dump = open(os.path.join(ENV["BACKUP_DIR"], f"db-{first}.sql"), "rb").read()
    with open(os.path.join(bad, "db-broken.sql"), "wb") as f:
        f.write(dump.replace(b"-- Dump completed",
                             b"UPDATE _sqlx_migrations SET checksum = 'x' WHERE version = 1;\n-- Dump completed"))
    with open(os.path.join(bad, "env"), "w") as f:
        f.write(re.sub(r"TOTP_ENCRYPTION_KEY=.*", "TOTP_ENCRYPTION_KEY=" + base64.b64encode(b"k" * 32).decode(), env_before))
    os.rename(os.path.join(bad, "env"), os.path.join(bad, ".env"))
    subprocess.run(["tar", "-czf", "config-broken.tar.gz", ".env"], cwd=bad, check=True)
    out = run("scripts/restore.sh", os.path.join(bad, "db-broken.sql"), "--yes", ok=False)
    check("back as it was before" in out, "says so")
    run("docker", "compose", "up", "-d", "--wait", "app")
    check(state() == later and open(env_file).read() == env_before, "database and .env are as before")
    check(admin.get("/admin")[0] == 200 and "/login" not in admin.url, "still signed in")

    step("restore, and go back again")
    out = run("scripts/restore.sh", first, stdin="restore\n")
    check(state() == before, "exactly the backup")
    check("from_a_newer_version" not in sql("SHOW TABLES"), "newer tables are gone")
    check(Browser().get("/p/later")[0] == 404 and downloads_work(), "the site shows it")
    check(sql("SELECT object_key, status FROM r2_objects") == "tool/v1/a.bin\tuploaded\n"
          and sql("SELECT object_key FROM r2_deletions") == "tool/v1/later.bin\n",
          "R2: the good copy stays, the newer one is to be deleted")
    admin.get("/admin")
    check(admin.url.endswith("/login"), "everyone is signed out")
    check("restore-backup" in sql("SELECT action FROM audit_log"), "in the log")
    undo = re.search(r"how it was before: scripts/restore\.sh (\S+)", out).group(1)
    run("scripts/restore.sh", undo, "--yes")
    check(state() == later and Browser().get("/p/tool/v1/later.bin") == (200, b"later"), "undone")

    step("move to an empty machine, from an encrypted backup")
    run("gpg", "--batch", "--passphrase", "", "--quick-gen-key", "backup-test", "default", "default", "never")
    moved = state()
    last = backup(BACKUP_GPG_RECIPIENT="backup-test")
    left = [f for f in os.listdir(ENV["BACKUP_DIR"]) if last in f and not f.endswith((".gpg", ".sha256"))]
    check(not left, "nothing readable is left")
    run("docker", "compose", "down", "-v")
    as_root("cp -a /w/site/data/storage /w/storage-copy && rm -rf /w/site/data")
    shutil.rmtree(SITE)
    copy_repo()
    # One stored file is damaged in the copy: it must be reported.
    as_root("f=$(find /w/storage-copy -type f -size 5c | head -n 1) && test -n \"$f\" && echo x > $f")
    out = run("scripts/restore.sh", last, "--storage", os.path.join(WORK, "storage-copy"), "--yes")
    check("2 to copy, 1 missing" in out, "counts the stored files")
    check(state() == moved, "same database")
    check(downloads_work(), "same files")
    check("uploaded" not in sql("SELECT status FROM r2_objects"), "R2: nothing is assumed on a new machine")

    b = Browser()
    b.post("/login", "/login", username="admin", password=PW)
    check(b.url.endswith("/login/2fa"), "same password")
    b.post("/login/2fa", "/login/2fa", code=totp(key, 1))
    check(b.url.endswith("/admin"), "same authenticator app")
    print(f"backup and restore passed in {time.time() - STARTED:.0f}s")


try:
    main()
except BaseException:
    if os.path.isfile(os.path.join(SITE, ".env")):
        print(run("docker", "compose", "logs", "--tail", "8", ok=None), file=sys.stderr)
    raise
finally:
    if os.path.isfile(os.path.join(SITE, ".env")):
        run("docker", "compose", "down", "-v", "--rmi", "local", ok=None)
    as_root("rm -rf /w/site /w/storage-copy")
    shutil.rmtree(WORK, ignore_errors=True)
