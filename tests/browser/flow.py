"""Real-browser smoke test (headless Chromium via Playwright).

Unit and HTTP tests set request headers themselves; only a real browser shows
what it actually sends (e.g. `Origin: null` under `Referrer-Policy:
no-referrer`, which once made every form fail with 403). Covers setup,
sign-out, sign-in, an admin form, the footer Login link, and a member's
account request, approval, sign-in and first project, then passkeys (with
Chromium's virtual authenticator) and "Require two-factor authentication".
Needs TOTP_ENABLED=true and PUBLIC_URL set to the address below. Exits
non-zero on failure.

  python3 tests/browser/flow.py http://localhost:8080    # against a FRESH site
"""

import sys

from playwright.sync_api import sync_playwright

BASE = sys.argv[1].rstrip("/")
PW = "correct horse battery"


def expect(cond, msg):
    if not cond:
        print("FAIL:", msg)
        sys.exit(1)
    print("ok:", msg)


with sync_playwright() as p:
    browser = p.chromium.launch()
    page = browser.new_page()
    posts = {}
    page.on("request", lambda r: posts.update({r.url: r.headers}) if r.method == "POST" else None)

    page.goto(BASE + "/setup")
    page.fill("#username", "admin")
    page.fill("#password", PW)
    page.fill("#password_confirm", PW)
    page.click("button[type=submit]")
    page.wait_for_load_state()
    origin = posts.get(BASE + "/setup", {}).get("origin")
    expect(origin == BASE, f"setup form sent Origin {origin!r}")
    expect(page.url == BASE + "/admin", f"setup lands on /admin (got {page.url})")

    page.click("text=Sign out")
    page.wait_for_load_state()
    page.goto(BASE + "/login")
    page.fill("#username", "admin")
    page.fill("#password", PW)
    page.click("button[type=submit]")
    page.wait_for_load_state()
    expect(page.url == BASE + "/admin", f"login lands on /admin (got {page.url})")

    page.goto(BASE + "/admin/projects")
    page.fill("#name", "Browser Project")
    page.click("text=Create project")
    page.wait_for_load_state()
    expect("/admin/projects/" in page.url, f"admin form accepted (got {page.url})")

    page.goto(BASE + "/p/browser-project")
    expect(page.title().startswith("Browser Project"), "public page renders")

    # Open account requests (Settings), as the admin.
    page.goto(BASE + "/admin/settings")
    page.check("input[name=registration_open]")
    page.click("text=Save settings")
    page.wait_for_load_state()
    expect(page.is_visible("text=Settings saved."), "settings saved")

    # A visitor follows the footer link and requests an account.
    member = browser.new_context().new_page()
    member.on("request", lambda r: posts.update({r.url: r.headers}) if r.method == "POST" else None)
    member.goto(BASE + "/")
    member.click("footer >> text=Login")
    member.wait_for_load_state()
    expect(member.url == BASE + "/login", f"footer Login link (got {member.url})")
    member.click("text=Request access")
    member.wait_for_load_state()
    member.fill("#username", "member1")
    member.fill("#password", PW)
    member.fill("#password_confirm", PW)
    member.fill("#note", "hello from the browser test")
    member.click("text=Send request")
    member.wait_for_load_state()
    origin = posts.get(BASE + "/register", {}).get("origin")
    expect(origin == BASE, f"register form sent Origin {origin!r}")
    expect(member.is_visible("text=Request received"), "account requested")

    member.goto(BASE + "/login")
    member.fill("#username", "member1")
    member.fill("#password", PW)
    member.click("button[type=submit]")
    member.wait_for_load_state()
    expect(member.is_visible("text=awaiting approval"), "pending account cannot sign in yet")

    # The admin approves it.
    page.goto(BASE + "/admin/users")
    page.click("text=Approve")
    page.wait_for_load_state()
    expect(page.is_visible("text=Account approved"), "admin approved the request")

    member.goto(BASE + "/login")
    member.fill("#username", "member1")
    member.fill("#password", PW)
    member.click("button[type=submit]")
    member.wait_for_load_state()
    expect(member.url == BASE + "/my/projects", f"member lands on /my/projects (got {member.url})")
    member.fill("#name", "Member Project")
    member.click("text=Create project")
    member.wait_for_load_state()
    expect("/my/projects/" in member.url, f"member form accepted (got {member.url})")
    expect(member.is_visible("text=awaiting review"), "member project awaits review")

    # The admin adds a passkey and signs in with it.
    cdp = page.context.new_cdp_session(page)
    cdp.send("WebAuthn.enable")
    cdp.send("WebAuthn.addVirtualAuthenticator", {"options": {
        "protocol": "ctap2", "transport": "internal", "hasResidentKey": True,
        "hasUserVerification": True, "isUserVerified": True,
        "automaticPresenceSimulation": True}})
    problems = []
    page.on("console", lambda m: problems.append(m.text) if m.type == "error" else None)
    page.goto(BASE + "/admin/2fa")
    page.fill("#k-name", "Test vault")
    page.fill("#k-password", PW)
    page.click("text=Add a passkey")
    page.click("button:has-text('Create passkey')")
    page.wait_for_selector("text=Passkey added.")
    expect(page.locator(".recovery-codes li").count() == 10, "passkey added, 10 recovery codes shown")

    page.click("text=Sign out")
    page.wait_for_load_state()
    page.goto(BASE + "/login")
    page.fill("#username", "admin")
    page.fill("#password", PW)
    page.click("button[type=submit]")
    page.wait_for_load_state()
    expect(page.url == BASE + "/login/2fa", f"second factor asked (got {page.url})")
    page.click("button:has-text('Use a passkey')")
    page.wait_for_url(BASE + "/admin")
    expect(True, "signed in with the passkey")

    # Something drastic asks for the password and the passkey again.
    page.goto(BASE + "/admin/update")
    expect(page.locator("a.version").inner_text().startswith("v"), "version shown next to the name")
    if len(sys.argv) > 2:
        page.screenshot(path=sys.argv[2] + "/update.png", full_page=True)
    page.click("text=Undo this update")
    page.wait_for_load_state()
    if len(sys.argv) > 2:
        page.screenshot(path=sys.argv[2] + "/undo.png", full_page=True)
    page.click("text=Cancel")
    page.click("text=Back up now")
    page.fill("#p-password", PW)
    page.click("button:has-text('Confirm with a passkey')")
    page.wait_for_url(BASE + "/admin/update")
    expect(page.is_visible("text=Asked the server"), "confirmed with the passkey")
    expect(not problems, f"no console or CSP errors {problems}")

    # Required for everyone: the member's open session is held at its 2FA page.
    page.goto(BASE + "/admin/settings")
    page.select_option("#require_2fa", "everyone")
    page.click("text=Save settings")
    page.wait_for_load_state()
    expect(page.is_visible("text=Settings saved."), "2FA required for everyone")
    member.goto(BASE + "/my/projects")
    expect(member.url == BASE + "/my/2fa", f"member must set up 2FA (got {member.url})")
    member.fill("#s-password", PW)
    member.click("button:has-text('Set up an authenticator app')")
    member.wait_for_load_state()
    expect(member.is_visible(".qr svg"), "QR code shown for authenticator apps")
    if len(sys.argv) > 2:
        member.locator(".qr").screenshot(path=sys.argv[2] + "/qr.png")
        member.screenshot(path=sys.argv[2] + "/setup.png", full_page=True)
        print("key", member.locator("code.hash").first.inner_text())
        page.goto(BASE + "/admin/2fa")
        page.screenshot(path=sys.argv[2] + "/2fa.png", full_page=True)
    browser.close()
print("browser flow passed")
