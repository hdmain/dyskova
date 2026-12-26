"""Drives the web panel in Chromium. Started by 05_web.sh."""
import base64, hashlib, hmac, json, os, secrets, ssl, struct, subprocess, sys, time, urllib.error, urllib.request
from selenium import webdriver
from selenium.webdriver.common.by import By
from selenium.webdriver.support.ui import Select

URL, WORK, SHOTS = (os.environ[k] for k in ("DYSKOVA_WEB", "DYSKOVA_WORK", "DYSKOVA_SHOTS"))
PORT = os.environ["DYSKOVA_PORT"]


def step(text): print("==", text, flush=True)
def ok(text): print("  ok:", text, flush=True)


def check(condition, text):
    if not condition:
        raise AssertionError(text)
    ok(text)


def server(*args, stdin=None):
    cmd = [os.environ["DYSKOVA_SRV"], "--config", f"{WORK}/server.toml", *args]
    return subprocess.run(cmd, input=stdin, capture_output=True, text=True, check=True).stdout.strip()


def client(*args, stdin=None):
    cmd = [os.environ["DYSKOVA_CLI"], "--data-dir", f"{WORK}/a", *args]
    return subprocess.run(cmd, input=stdin, capture_output=True, text=True, check=True).stdout.strip()


def totp(secret, at=None):
    key = base64.b32decode(secret + "=" * (-len(secret) % 8))
    digest = hmac.new(key, struct.pack(">Q", int((at or time.time()) // 30)), hashlib.sha1).digest()
    pos = digest[-1] & 15
    return f"{(struct.unpack('>I', digest[pos:pos + 4])[0] & 0x7FFFFFFF) % 10**6:06d}"


class Browser:
    def __init__(self, dark=False, url=URL):
        options = webdriver.ChromeOptions()
        for arg in ("--headless=new", "--no-sandbox", "--disable-dev-shm-usage", "--ignore-certificate-errors",
                    "--window-size=1280,860", f"--host-resolver-rules=MAP disk.example.com:443 {URL.split('/')[2]}"):
            options.add_argument(arg)
        options.set_capability("goog:loggingPrefs", {"browser": "ALL"})
        self.d = webdriver.Chrome(options=options, service=webdriver.ChromeService("/usr/bin/chromedriver"))
        if dark:
            self.d.execute_cdp_cmd("Emulation.setEmulatedMedia", {"features": [{"name": "prefers-color-scheme", "value": "dark"}]})
        self.d.get(url)

    def wait(self, what, test, seconds=15):
        end = time.time() + seconds
        while time.time() < end:
            try:
                found = test()
                if found:
                    return found
            except Exception:  # the page is being redrawn
                pass
            time.sleep(0.1)
        self.shot("failure")
        log = "\n".join(e["message"] for e in self.d.get_log("browser")[-5:])
        raise AssertionError(f"{what} did not happen; browser log: {log}\npage shows: {self.text()[:1500]}")

    def text(self): return self.d.find_element(By.TAG_NAME, "body").text
    def see(self, text, seconds=15): return self.wait(f"text {text!r}", lambda: text in self.text(), seconds)
    def gone(self, text): return self.wait(f"{text!r} to disappear", lambda: text not in self.text())

    def top(self):
        """The open dialog, or the whole page."""
        dialogs = self.d.find_elements(By.CSS_SELECTOR, "dialog[open]")
        return dialogs[-1] if dialogs else self.d.find_element(By.TAG_NAME, "body")

    def fill(self, **values):
        for name, value in values.items():
            def put():
                field = self.top().find_element(By.NAME, name)
                if field.tag_name == "select":
                    try: Select(field).select_by_visible_text(value)
                    except Exception: Select(field).select_by_value(value)
                elif field.get_attribute("type") == "checkbox":
                    if field.is_selected() != value: field.click()
                else:
                    field.clear(); field.send_keys(value)
                return True
            self.wait(f"field {name}", put)

    def click(self, text):
        def press():
            for b in self.top().find_elements(By.TAG_NAME, "button"):
                if b.text.strip() == text and b.is_displayed() and b.is_enabled():
                    b.click(); return True
        self.wait(f"button {text!r}", press)

    def row(self, text):
        def press():
            for r in self.d.find_elements(By.CSS_SELECTOR, "main tbody tr.pick"):
                if text in r.text:
                    if r.get_attribute("aria-selected") != "true": r.click()
                    return True
        self.wait(f"row {text!r}", press)

    def page(self, title, name):
        link = self.wait(f"menu entry {title}", lambda: self.d.find_element(By.CSS_SELECTOR, f"nav a[data-page={name}]"))
        link.click()
        self.wait(f"page {title}", lambda: self.d.title.startswith(title))
        time.sleep(0.4)

    def menu(self): return [a.get_attribute("data-page") for a in self.d.find_elements(By.CSS_SELECTOR, "nav a")]
    def shot(self, name): self.d.save_screenshot(f"{SHOTS}/{name}.png")

    def login(self, name, password, code=None):
        self.see("Sign in")
        self.fill(name=name, password=password)
        self.click("Sign in")
        if code:
            self.see("Code from your authenticator app")
            self.fill(code=code)
            self.click("Sign in")

    def problems(self):
        return [e["message"] for e in self.d.get_log("browser")
                if e["level"] == "SEVERE" and "Failed to load resource" not in e["message"]]


def fresh(length=15): return secrets.token_urlsafe(length)


admin_pw, enc_pw, bob_pw = fresh(), fresh(), fresh()
b = Browser()
others = []
try:
    step("first setup")
    b.see("Set up Dyskova"); b.shot("setup")
    b.fill(code="AAAAA-AAAAA", name="ann", password=admin_pw, encryption_password=enc_pw)
    b.click("Continue"); b.see("setup code is wrong"); ok("a wrong setup code is refused")
    b.fill(code=server("setup-code"), encryption_password=admin_pw)
    b.click("Continue"); b.see("must differ"); ok("the two passwords must differ")
    b.fill(encryption_password=enc_pw); b.click("Continue")
    recovery = b.wait("recovery key", lambda: b.d.find_element(By.ID, "recovery-key").text); b.shot("recovery")
    b.fill(recovery_key="wrong"); b.click("Finish setup"); b.see("not the recovery key"); ok("the recovery key must be confirmed")
    b.fill(recovery_key=recovery); b.click("Finish setup"); b.see("Devices online"); ok("setup leads to the dashboard")

    step("storage and disk")
    b.page("Storage", "storages"); b.click("Add"); b.fill(kind="Folder on this server"); b.click("Next")
    b.fill(name="disk1", path=f"{WORK}/store"); b.click("Add"); b.see("Ready")
    b.click("Add"); b.fill(kind="Encryption"); b.click("Next"); b.fill(name="safe", storage="disk1"); b.click("Add"); b.see("on disk1")
    ok("storages are added")
    b.row("safe"); b.click("Test"); b.see("reading and deleting worked"); b.shot("storage"); b.d.execute_script("document.querySelector('dialog').close()")
    b.click("Add"); b.fill(kind="S3"); b.click("Next")
    b.fill(name="far", endpoint="http://example.com", region="x", bucket="b", access_key="k", secret_key="s"); b.click("Add")
    b.see("only allowed for this machine"); b.click("Cancel"); ok("unencrypted S3 addresses are refused")
    b.click("Add"); b.fill(kind="FTP with TLS"); b.click("Next")
    b.fill(name="far", endpoint="ftp://example.com", folder="x", username="u", password="p"); b.shot("ftp"); b.click("Add")
    b.see("use ftps://"); b.click("Cancel"); ok("unencrypted FTP addresses are refused")
    b.click("Add"); b.fill(kind="Folder on this server"); b.click("Next"); b.fill(name="disk2", path=f"{WORK}/store2"); b.click("Add"); b.see("store2")
    b.click("Add"); b.fill(kind="Union"); b.click("Next"); b.fill(**{"name": "both", "storages-disk1": True, "storages-disk2": True, "policy": "all"}); b.click("Add"); b.see("disk1 + disk2 (mirror)")
    b.click("Add"); b.fill(kind="Encryption"); b.click("Next"); b.fill(name="sealed", storage="both"); b.click("Add"); b.see("on both")
    b.click("Add"); b.fill(kind="Compression"); b.click("Next"); b.fill(name="small", storage="sealed", level="9"); b.click("Add"); b.see("on sealed, level 9")
    b.click("Add"); b.fill(kind="Split into parts"); b.click("Next"); b.fill(name="parts", storage="small"); b.click("Add"); b.see("on small, 1.0 MiB")
    b.click("Add"); b.fill(kind="Combined folders"); b.click("Next"); b.fill(**{"name": "tree", "folders-disk2": "second"}); b.shot("combine"); b.click("Add"); b.see("second = disk2")
    b.click("Add"); b.fill(kind="Alias for a folder"); b.click("Next"); b.fill(name="part", storage="tree", path="nowhere"); b.click("Add"); b.see("has no folder")
    b.fill(path="second/x"); b.click("Add"); b.see("tree / second/x"); ok("every layer can be set up in the panel")
    b.click("Add"); b.fill(kind="Encryption"); b.click("Next"); b.fill(name="bad", storage="small"); b.click("Add"); b.see("Wrong order"); b.click("Cancel"); ok("a wrong order of layers is refused")
    b.shot("layers")
    b.page("Virtual disks", "disks"); b.click("Create"); b.fill(name="data", storage="safe (Encryption)"); b.shot("create-disk"); b.click("Create")
    b.see("0 B of 500 GiB"); ok("a disk is created")

    step("users")
    b.page("Users", "users"); b.click("Create"); b.fill(name="bob", password="short"); b.click("Create"); b.see("at least 10")
    b.fill(password=bob_pw); b.click("Create"); b.gone("At least 10"); b.see("bob"); ok("a user is created")

    step("pairing a device with a code from the panel")
    b.page("Devices", "devices"); b.click("Pair device"); b.click("Show code")
    code = b.wait("pairing code", lambda: b.d.find_element(By.ID, "pair-code").text); b.shot("pairing")
    b.d.execute_script("document.querySelector('dialog').close()")
    client("pair", f"127.0.0.1:{PORT}", "--name", "laptop", stdin=code)
    client("mount", "add", "data", f"{WORK}/mnt-a", "--cache", "64M")
    b.see("laptop", 20); b.see("Online", 20); ok("the device appears as online")
    with open(f"{WORK}/mnt-a/report.bin", "wb") as f: f.write(os.urandom(9 << 20))
    with open(f"{WORK}/mnt-a/old.txt", "w") as f: f.write("x" * 3000)
    client("flush", "--timeout", "30"); os.remove(f"{WORK}/mnt-a/old.txt")
    with open(f"{WORK}/mnt-a/report.bin", "rb") as f: f.read()
    client("flush", "--timeout", "30")

    step("dashboard shows real numbers")
    b.page("Dashboard", "dashboard")
    def tile(label): return next(t.text for t in b.d.find_elements(By.CSS_SELECTOR, ".tile") if t.text.startswith(label))
    def same():
        stats = json.loads(client("status", "--json"))[0]["stats"]
        reads = stats["hits"] + stats["misses"]
        return (reads > 0 and stats["cache_used"] > 9 << 20 and stats["pending_ops"] == 0
                and f"{stats['cache_used'] / 2**20:.1f} MiB" in tile("Cache in use")
                and f"{stats['hits']} of {reads} reads" in tile("Cache hit rate") and "0 changes" in tile("Pending uploads"))
    b.wait("the numbers of the client", same, 20); ok("cache usage, hit rate and pending uploads match the client")
    check("9.0 MiB" in tile("Files") and "1 file on 1 disk" in tile("Files"), "the used space matches the files")
    b.wait("traffic of the upload", lambda: any(p["received"] > 9 << 16 for p in
           b.d.execute_async_script("const f = arguments[0]; fetch('/api/dashboard').then(r => r.json()).then(d => f(d.traffic))")), 25)
    b.wait("chart", lambda: "MiB/s" in b.d.find_element(By.CSS_SELECTOR, ".chart").text or "KiB/s" in b.d.find_element(By.CSS_SELECTOR, ".chart").text)
    chart = b.d.find_element(By.CSS_SELECTOR, ".chart svg")
    webdriver.ActionChains(b.d).move_to_element_with_offset(chart, 300, 0).perform(); b.see("received"); b.shot("dashboard")
    ok("the transfer chart has data and a tooltip")

    step("trash, backups, logs, settings")
    b.page("Trash", "trash"); b.see("/old.txt"); b.shot("trash"); b.row("/old.txt"); b.click("Restore"); b.see("The trash of this disk is empty")
    b.wait("restored file", lambda: os.path.getsize(f"{WORK}/mnt-a/old.txt") == 3000); ok("a file is restored from the trash")
    b.page("Backups", "backups"); b.click("Back up now"); b.see("Backup finished", 30); b.see("1 entry"); b.shot("backups"); ok("a backup is made and listed")
    b.page("Logs", "logs"); b.see("made a metadata backup"); b.shot("logs")
    b.fill_search = b.d.find_element(By.CSS_SELECTOR, "input[type=search]"); b.fill_search.send_keys("created disk"); b.see("1 entry"); ok("logs are listed and searchable")
    b.page("Settings", "settings"); b.shot("settings")
    b.fill(trash_days="14", encryption="AES-256-GCM", upload_limit="0"); b.click("Save settings"); b.see("Settings saved")
    saved = server("settings")
    check('"trash_days": 14' in saved and '"aes-256-gcm"' in saved, "settings reach the server")
    b.fill(trash_days="0"); b.click("Save settings"); b.see("between 1 and 3650"); ok("invalid settings are refused")

    step("upload links")
    b.page("Upload links", "uploads"); b.see("There is no upload link yet"); b.click("Create link"); b.fill(folder="../x"); b.click("Create"); b.see("folder is not valid")
    b.fill(folder="from/phone", name="photos"); b.shot("upload-create"); b.click("Create")
    url = b.wait("link", lambda: b.d.find_element(By.ID, "upload-url").text); b.shot("upload-link")
    command = b.d.find_element(By.ID, "upload-file").text
    b.top().find_element(By.CSS_SELECTOR, "[aria-label=Close]").click(); b.see("Open"); b.see("data: /from/phone")
    guest = Browser(url=url); others.append(guest)
    guest.see("choose everything at once"); guest.shot("send")
    big = os.urandom((21 << 20) + 5)
    os.makedirs(f"{WORK}/album/deep")
    with open(f"{WORK}/zdjęcie 1#?.bin", "wb") as f: f.write(big)
    open(f"{WORK}/empty.txt", "w").close()
    with open(f"{WORK}/album/deep/a.txt", "w") as f: f.write("in a folder")
    guest.d.execute_script("document.querySelectorAll('input[type=file]').forEach((i) => i.classList.remove('hidden'))")
    guest.d.find_element(By.NAME, "files").send_keys(f"{WORK}/zdjęcie 1#?.bin\n{WORK}/empty.txt")
    guest.see("Everything was sent. This link is now closed.", 30); guest.shot("send-done")
    got = f"{WORK}/mnt-a/from/phone"
    def read(path):
        with open(path, "rb") as f: return f.read()
    b.wait("the files on the device", lambda: read(f"{got}/zdjęcie 1#?.bin") == big and read(f"{got}/empty.txt") == b""); ok("files sent in a browser appear on the device")
    b.see("Used"); b.see("21.0 MiB"); guest.d.refresh(); guest.see("This link was used"); ok("the link works once")
    b.click("Create link"); b.fill(folder="", once=False); b.click("Create")
    url = b.wait("link", lambda: b.d.find_element(By.ID, "upload-url").text); command = b.d.find_element(By.ID, "upload-folder").text
    b.top().find_element(By.CSS_SELECTOR, "[aria-label=Close]").click()
    guest.d.get(url); guest.see("Drop files")
    guest.d.execute_script("document.querySelectorAll('input[type=file]').forEach((i) => i.classList.remove('hidden'))")
    guest.d.find_element(By.NAME, "folder").send_keys(f"{WORK}/album"); guest.see("Everything was sent.")
    b.wait("the folder", lambda: read(f"{WORK}/mnt-a/album/deep/a.txt") == b"in a folder"); ok("a folder keeps its structure")
    # The command that the panel shows, exactly as it is.
    os.rename(f"{WORK}/album", f"{WORK}/second")
    said = subprocess.run(command.replace("FOLDER", "second"), shell=True, cwd=WORK, capture_output=True, text=True).stdout
    check("Received 1 file (" in said, "the shown command works")
    b.wait("the second folder", lambda: read(f"{WORK}/mnt-a/second/deep/a.txt") == b"in a folder")
    b.row("until"); b.click("Delete"); b.click("Delete"); b.see("Link deleted"); guest.d.refresh(); guest.see("was deleted"); ok("a deleted link stops working")

    step("Proxmox")
    port = str(int(URL.rsplit(":", 1)[1].strip("/")) + 7)
    b.page("Proxmox", "proxmox"); b.see("The service for Proxmox is off"); b.see("There is no Proxmox backup yet")
    b.page("Settings", "settings"); b.fill(pbs_port="80"); b.click("Save settings"); b.see("between 1024 and 65535")
    b.fill(web=False, pbs=True, pbs_port=port); b.click("Save settings"); b.see("Settings saved")
    check('"web": false' in server("settings"), "the way through the web port can be turned off")
    b.fill(web=True); b.click("Save settings"); b.wait("saved setting", lambda: '"web": true' in server("settings"))
    b.page("Proxmox", "proxmox"); b.gone("The service for Proxmox is off"); b.click("Create token"); b.fill(name="pve"); b.click("Create")
    login = b.wait("token", lambda: b.d.find_element(By.ID, "token-login").text); secret = b.d.find_element(By.ID, "token-secret").text; b.shot("token")
    check(login == "ann@pbs!pve" and len(secret) == 64, "a token is created and shown once")
    b.top().find_element(By.CSS_SELECTOR, "[aria-label=Close]").click(); b.see(f"127.0.0.1:{port}"); b.shot("proxmox")
    raw = ssl.get_server_certificate(("127.0.0.1", int(port)))
    fingerprint = hashlib.sha256(ssl.PEM_cert_to_DER_cert(raw)).hexdigest()
    check(b.d.find_element(By.ID, "fingerprint").text.replace(":", "") == fingerprint, "the page shows the fingerprint of the service")
    request = urllib.request.Request(f"https://127.0.0.1:{port}/api2/json/admin/datastore", headers={"Authorization": f"PBSAPIToken={login}:{secret}"})
    trust = ssl.create_default_context(cadata=raw); trust.check_hostname = False
    check(json.load(urllib.request.urlopen(request, context=trust))["data"] == [{"store": "data"}], "the token opens the service")
    b.row("pve"); b.click("Delete token"); b.click("Delete"); b.see("Token deleted"); b.see("There is no token yet")
    try: urllib.request.urlopen(request, context=trust); check(False, "a deleted token was accepted")
    except urllib.error.HTTPError as e: check(e.code == 401, "a deleted token is refused")

    step("roles")
    bob = Browser(dark=True); others.append(bob)
    bob.login("bob", bob_pw); bob.see("Devices online")
    check(bob.menu() == ["dashboard", "disks", "uploads", "trash", "proxmox", "devices", "account"], "a user sees only their pages")
    away = Browser(url="https://disk.example.com"); others.append(away)
    away.login("bob", bob_pw); away.see("Devices online"); away.page("Proxmox", "proxmox")
    away.see("systemctl enable --now dyskova-proxmox@disk.example.com"); away.shot("proxmox-tunnel")
    away.page("Devices", "devices"); away.click("Pair device")
    away.see("dyskova pair https://disk.example.com"); ok("behind a proxy the panel shows its address in the commands")
    bob.d.get(URL + "/#users"); time.sleep(0.5)
    check(bob.d.title.startswith("Dashboard"), "admin pages cannot be opened by address")
    bob.page("Virtual disks", "disks"); bob.see("You have no virtual disk yet"); ok("other people's disks are hidden")
    b.page("Virtual disks", "disks"); b.row("data"); b.click("Edit")
    b.top().find_element(By.CSS_SELECTOR, "input[name^=access]").click(); b.click("Save"); b.see("Disk changed"); b.see("bob")
    bob.page("Dashboard", "dashboard"); bob.page("Virtual disks", "disks"); bob.see("500 GiB"); bob.shot("user-dark"); ok("a shared disk appears")
    bob.d.set_window_size(400, 800); bob.page_width = bob.d.execute_script("return document.documentElement.scrollWidth <= window.innerWidth")
    bob.d.find_element(By.ID, "menu-button").click(); bob.shot("phone")
    check(bob.page_width, "the page fits a narrow window"); bob.d.set_window_size(1280, 860)

    step("second factor")
    bob.page("My account", "account"); bob.click("Turn on"); bob.fill(password="wrong password"); bob.click("Next"); bob.see("current password is wrong")
    bob.fill(password=bob_pw); bob.click("Next")
    secret = bob.wait("secret", lambda: bob.d.find_element(By.ID, "totp-secret").text); bob.shot("totp")
    bob.fill(code="000000"); bob.click("Turn on"); bob.see("code is wrong")
    used = totp(secret); bob.fill(code=used); bob.click("Turn on"); bob.see("needs a code"); ok("the second factor is turned on")
    bob.d.find_element(By.ID, "sign-out").click(); bob.login("bob", bob_pw, used); bob.see("is wrong"); ok("a used code is refused")
    bob.fill(code=totp(secret, time.time() + 30)); bob.click("Sign in"); bob.see("Devices online"); ok("signing in works with a new code")
    server("user", "reset-totp", "bob")
    bob.d.find_element(By.ID, "sign-out").click(); bob.login("bob", bob_pw); bob.see("Devices online"); ok("the command line turns it off")

    step("revoking access")
    b.page("Users", "users"); b.row("bob"); b.click("Edit"); b.fill(disabled=True); b.click("Save"); b.see("Disabled")
    bob.d.get(URL + "/#disks"); bob.d.refresh(); bob.see("Sign in"); ok("a disabled user is signed out")
    b.page("Devices", "devices"); b.row("laptop"); b.click("Revoke"); b.click("Revoke"); b.see("Revoked"); ok("a device is revoked")
    b.page("Storage", "storages"); b.row("disk1"); b.click("Remove"); b.click("Remove"); b.see("built on top"); b.click("Cancel"); ok("a storage in use cannot be removed")
    b.page("Virtual disks", "disks"); b.row("data"); b.click("Delete"); b.fill(name="wrong"); b.click("Delete for good"); b.see("does not match")
    b.fill(name="data"); b.click("Delete for good"); b.see("There is no virtual disk yet"); ok("deleting a disk needs its name")

    step("login limit")
    b.d.find_element(By.ID, "sign-out").click(); b.see("Sign in"); b.shot("login")
    for _ in range(5):
        b.login("ann", "wrong password"); b.see("is wrong"); b.d.refresh()
    b.login("ann", admin_pw); b.see("Too many failed attempts"); ok("guessing is stopped, even with the right password")
    problems = b.problems() + bob.problems() + guest.problems()
    check(not problems, f"no script errors or policy violations {problems}")
except AssertionError as e:
    print("  FAILED:", e); b.shot("failure"); sys.exit(1)
finally:
    for x in [b, *others]: x.d.quit()
