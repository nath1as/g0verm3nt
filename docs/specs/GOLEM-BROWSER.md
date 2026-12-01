# Golem in the browser: its own profiles and logins

*Design, 2026-12-01; the owner's answers to the open questions are folded in (section 7). Building waits for permissions and secrets. The owner's brief: golem can use the browser on the user's machine, keeps its own browser profiles, manages its own passwords, and remembers usernames and passwords the user gives it in its dotfile. This builds on `GOLEM-PERMISSIONS.md` (modes, rules, secrets) and on the effector (`EFFECTOR.md`); it needs both first.*

## 1. Shape

- **The browser runs on the user's machine, driven by golem.** The mind asks; golem's permission engine decides; golem acts. Like every other effect, nothing runs on our servers.
- **Firefox and Chromium-family browsers, both first-class** (the owner uses Firefox). Golem's own profiles are driven through WebDriver BiDi, the automation protocol both families implement. Firefox is the first target.
- **Golem's own profiles.** Golem starts the browser with profile directories it owns (`$XDG_DATA_HOME/golem/browser/<browser>/<profile>/`). A profile keeps its cookies, so a site stays signed in between uses. Profiles can be per purpose (`default`, `work`, `shopping`) and the mind may create one.
- **The user's everyday browser too, when the user shares it.** A small golem browser extension (one WebExtension for Firefox and Chromium) talks to golem on the same machine through the browser's native-messaging channel. The user shares a tab or a window with golem from the extension's button; golem can then read and act in what was shared, under the site's mode (section 4). Nothing is shared by default, sharing is visible in the browser, and it ends when the user stops it or closes the tab. Golem never reads the everyday browser's saved passwords or cookie store; it works through the pages, where the user is already signed in.
- **Visible by default.** The browser window is shown so the user can watch and take over; a headless mode exists for background work.

## 2. What the mind can do

Tools, each one a request to golem:

| Tool | Does |
|---|---|
| `browser_open`, `browser_navigate`, `browser_back`, `browser_tabs` | Open a profile, go to an address, manage tabs |
| `browser_read` | Return the page as structured text (headings, links, form fields with labels, buttons), not raw HTML. A screenshot only on request, for models that can see |
| `browser_click`, `browser_type`, `browser_select`, `browser_scroll`, `browser_wait` | Act on an element named from the last read |
| `browser_download`, `browser_upload` | Into and out of the thread's folder only |
| `login_list`, `login_use`, `login_create` | Section 3 |

Page text is **untrusted content**: it enters the mind's context marked as such, the daemon's existing taint rules apply (actions that send data out are asked about while untrusted content is present), and `/forget-untrusted` drops it.

## 3. Logins: the mind uses them, it never sees them

Logins live beside the other secrets, in `secrets.toml` (mode `0600`):

```toml
[logins."github.com"]
username = "me"
password = "…"
origin = "https://github.com"        # where it may be typed; set when added
profile = "default"
note = "personal account"
```

- **Adding.** `/login add <site>` asks for the username and then the password with masked entry. `golem login-site add <site>` reads them from standard input. The user can also say "remember my login for example.com" and golem opens the masked entry; a password typed into the conversation itself is refused and scrubbed, with a pointer to `/login add`.
- **What the mind knows.** Site, username, profile and note. Never the password.
- **Using.** `login_use(site)` makes golem find the sign-in form on the current page and type the username and password itself. The password travels from the file to the browser inside golem and nowhere else. Text read back from the page has every stored password (and its common encodings) scrubbed, and password fields are never read.
- **Bound to the site.** A password is typed only when the page's top-level address matches the login's `origin`, and never into a frame from another site. A page that says "enter your GitHub password here" on another address gets nothing. This is the main defence against a page tricking the mind.
- **Creating.** `login_create(site, username)` makes golem generate a strong password, store it, and fill the sign-up form. The mind never sees it; the user can see it with `/login show <site>` after confirming.
- **Second factors.** A login may carry a one-time-code seed (`totp = "…"`, added with `/login add <site> --totp`, masked entry). Golem then generates the code and types it itself, bound to the same site; the mind sees neither the seed nor the code. An app approval, a text message or a passkey still stops the flow and asks the user, who completes it in the visible window. (Keeping a password and its second factor in one file means that file alone opens the account; the keyring option below matters more once seeds are stored.)
- **Storage.** A plain file readable only by the user, as asked. An option to keep these in the operating system's keyring instead is planned for all secrets.

## 4. Permissions by site, in the same words as folders

A site has a mode, as a folder does:

| Mode | The agent may |
|---|---|
| `observes` (default for any site) | Open and read pages |
| `works within` | Also click, type and submit forms; sign in with a stored login after the first approval |
| `owns` | Anything on that site without asking, including signing in |

- Rules add detail (`action = "browse" | "interact" | "login" | "download" | "upload"`, matched by site), with the same five prompt answers and the same audit log.
- Some actions are asked about in every mode except `owns`, by pattern on the page and the element: paying, deleting an account or data, sending a message or post, changing a password or security setting. As with destructive commands this is best effort, and the interface says so.
- When the agent owns the **system** (dangerzone, system-wide), every site is `owns`.
- The browser profiles directory and the secrets file are unreadable to file tools and confined commands outside dangerzone.

## 5. Risks, stated plainly

- In the everyday browser the user is already signed in everywhere, so site-bound passwords protect nothing there; the site modes and the ask-before-irreversible rule are the only brakes. Sharing is per tab or window for that reason.
- A browser is the widest door for hostile text to reach the mind. Site-bound passwords, untrusted-content marking and the ask-before-irreversible rule reduce the damage; they do not remove it. A mind that owns a site can be talked into misusing it by a page on that site.
- Passwords in a file are as safe as the user's account on the machine.
- Many sites forbid automated use in their terms, and some block it. That is the user's call per site.

## 6. Order of work, if approved

1. After permissions and secrets land: logins in `secrets.toml`, `/login add|list|remove|show`, scrubbing.
2. Browser control in golem's effector over WebDriver BiDi, Firefox first then Chromium: launch with a golem profile, the read/act tools, long-lived browser process, downloads and uploads confined to the thread's folder.
2a. The golem extension and native-messaging bridge for the everyday browser: share and stop sharing, the same read/act tools over shared tabs.
3. `login_use` and `login_create` with site binding; the sign-in flow; one-time codes from stored seeds; hand-off for other second factors.
4. Site modes and rules in `/permissions`; the irreversible-action patterns; audit.
5. Tests: site binding (including look-alike addresses, sub-frames, redirects); the password never appears in anything sent to the server, in the transcript, the audit log or a rendered frame; scrubbing of read-back text; a local test site for sign-in, sign-up and a second-factor stop.

## 7. Decided by the owner (2026-12-01)

1. Golem uses its own profiles **and** the user's everyday browser when shared.
2. One-time-code seeds are stored and used by golem.
3. Firefox and Chromium-family browsers are both supported; Firefox first.
