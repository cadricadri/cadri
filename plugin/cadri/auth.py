"""Credentials, refresh, and device sign-in, shared by hooks and `cadri login`.

Credentials live in ~/.config/cadri/credentials.json (mode 0600), keyed by the
normalized server URL. Each URL may hold a single legacy token entry, or several
accounts:

  {"<url>": {"access_token", "refresh_token", "expires_at"}}
  {"<url>": {"active_account": "<user_id>", "accounts": {"<user_id>": {...}}}}

Known accounts (email, org) also live in accounts.json next to credentials.
A sign-in a hook started but the user has not approved yet lives in
pending-login.json next to it, so every hook in every session shows the same code.

Refresh tokens are single-use. Hooks, the MCP server, and the CLI run at the same
time, so every change to credentials.json, and every refresh, holds
credentials.lock. A refresh re-reads the slot under that lock and keeps a token
another process already rotated instead of spending the old one again.
"""

from __future__ import annotations

import contextlib
import json
import os
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Iterator

from . import version as plugin_version
from .state import LockTimeout, locked

DEFAULT_URL = "https://app.cadri.io"
REFRESH_MARGIN_SECONDS = 60
DEFAULT_PORTS = {"http": 80, "https": 443}
# A writer that is not refreshing finishes in milliseconds; a refresh waits on the network.
LOCK_SECONDS = 10.0


class AuthFailure(Exception):
    pass


class SignInUnsupported(AuthFailure):
    """The server has no sign-in, as when it runs without auth; requests go through unsigned."""


def normalize_url(url: str) -> str:
    parts = urllib.parse.urlsplit(url.strip())
    scheme = parts.scheme.lower()
    host = (parts.hostname or "").lower()
    if ":" in host:
        host = f"[{host}]"
    if parts.port and parts.port != DEFAULT_PORTS.get(scheme):
        host = f"{host}:{parts.port}"
    return urllib.parse.urlunsplit((scheme, host, parts.path.rstrip("/"), "", ""))


def server_url(override: str | None = None) -> str:
    """--url, then CADRI_URL, then the server `cadri init` last set up, then hosted Cadri."""
    return normalize_url(override or os.environ.get("CADRI_URL") or saved_url() or DEFAULT_URL)


def config_path() -> Path:
    return Path.home() / ".config" / "cadri" / "config.json"


def saved_url() -> str | None:
    try:
        data = json.loads(config_path().read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    url = data.get("url") if isinstance(data, dict) else None
    return url if isinstance(url, str) and url else None


def save_url(base: str) -> None:
    """Remember the server for hooks, which run without the CADRI_URL of the shell that ran init."""
    path = config_path()
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    path.write_text(json.dumps({"url": normalize_url(base)}, indent=2) + "\n", encoding="utf-8")


def credentials_path() -> Path:
    return Path.home() / ".config" / "cadri" / "credentials.json"


_held = threading.local()
_thread_lock = threading.RLock()


@contextlib.contextmanager
def credentials_lock(timeout: float = LOCK_SECONDS) -> Iterator[None]:
    """Hold credentials.lock. Re-entrant within one thread; raises LockTimeout."""
    depth = getattr(_held, "depth", 0)
    if depth:
        _held.depth = depth + 1
        try:
            yield
        finally:
            _held.depth -= 1
        return
    if not _thread_lock.acquire(timeout=timeout):
        raise LockTimeout(str(credentials_path()))
    try:
        path = credentials_path().with_name("credentials.lock")
        path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        with locked(path, timeout=timeout):
            _held.depth = 1
            try:
                yield
            finally:
                _held.depth = 0
    finally:
        _thread_lock.release()


def load_credentials() -> dict:
    try:
        with open(credentials_path(), encoding="utf-8") as handle:
            data = json.load(handle)
    except FileNotFoundError:
        return {}
    except (OSError, json.JSONDecodeError) as exc:
        print(f"cadri: could not read {credentials_path()}: {exc}", file=sys.stderr)
        return {}
    return data if isinstance(data, dict) else {}


def save_credentials(data: dict) -> None:
    path = credentials_path()
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    # mkstemp creates the file 0600 in the same directory, so os.replace is atomic.
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=".credentials-", suffix=".json")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(data, handle, indent=2)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def update_entry(base: str, entry: dict | None) -> None:
    with credentials_lock():
        data = load_credentials()
        if entry is None:
            data.pop(base, None)
        else:
            data[base] = entry
        save_credentials(data)


def accounts_path() -> Path:
    return credentials_path().with_name("accounts.json")


def load_accounts_index() -> dict:
    try:
        data = json.loads(accounts_path().read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return {}
    return data if isinstance(data, dict) else {}


def save_accounts_index(data: dict) -> None:
    path = accounts_path()
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=".accounts-", suffix=".json")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(data, handle, indent=2)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def remember_account(base: str, identity: dict) -> None:
    user_id = identity.get("user_id")
    if not isinstance(user_id, str) or not user_id:
        return
    data = load_accounts_index()
    rows = data.get("accounts") if isinstance(data.get("accounts"), list) else []
    kept = [
        row
        for row in rows
        if isinstance(row, dict)
        and not (row.get("url") == base and row.get("user_id") == user_id)
    ]
    kept.append(
        {
            "url": base,
            "user_id": user_id,
            "email": identity.get("email"),
            "org_id": identity.get("org_id"),
        }
    )
    data["accounts"] = kept
    data["default"] = {"url": base, "user_id": user_id}
    save_accounts_index(data)


def list_accounts(base: str | None = None) -> list[dict]:
    """Known accounts for `base` (or every URL), newest remembered last."""
    wanted = normalize_url(base) if base else None
    data = load_credentials()
    found: list[dict] = []
    for url, entry in data.items():
        if wanted and url != wanted:
            continue
        if not isinstance(entry, dict):
            continue
        accounts = entry.get("accounts")
        if isinstance(accounts, dict) and accounts:
            active = entry.get("active_account")
            for user_id, tokens in accounts.items():
                if not isinstance(tokens, dict):
                    continue
                found.append(
                    {
                        "url": url,
                        "user_id": user_id,
                        "email": tokens.get("email"),
                        "org_id": tokens.get("org_id"),
                        "active": user_id == active,
                    }
                )
            continue
        if entry.get("access_token"):
            found.append(
                {
                    "url": url,
                    "user_id": None,
                    "email": None,
                    "org_id": None,
                    "active": True,
                }
            )
    return found


def use_account(base: str, selector: str) -> dict:
    """Make `selector` (user id or email) the active account for `base`."""
    with credentials_lock():
        data = load_credentials()
        entry = data.get(base)
        if not isinstance(entry, dict) or not isinstance(entry.get("accounts"), dict):
            raise AuthFailure(f"no multi-account credentials for {base}; run cadri login")
        accounts = entry["accounts"]
        match = None
        needle = selector.strip().lower()
        for user_id, tokens in accounts.items():
            if not isinstance(tokens, dict):
                continue
            email = str(tokens.get("email") or "").lower()
            if user_id == selector or user_id.lower() == needle or email == needle:
                match = user_id
                break
        if match is None:
            raise AuthFailure(f"no saved account matching {selector!r} for {base}")
        data[base] = {**entry, "active_account": match}
        save_credentials(data)
    tokens = accounts[match]
    remember_account(
        base,
        {
            "user_id": match,
            "email": tokens.get("email"),
            "org_id": tokens.get("org_id"),
        },
    )
    return {"url": base, "user_id": match, "email": tokens.get("email"), "org_id": tokens.get("org_id")}


def host_entry(base: str) -> dict | None:
    entry = load_credentials().get(base)
    return entry if isinstance(entry, dict) else None


def resolve_account_id(base: str, account: str | None = None) -> str | None:
    if account:
        return account
    env = os.environ.get("CADRI_ACCOUNT", "").strip()
    if env:
        return env
    entry = host_entry(base)
    if not isinstance(entry, dict):
        return None
    active = entry.get("active_account")
    return active if isinstance(active, str) and active else None


def token_slot(base: str, account: str | None = None) -> dict | None:
    """The credential dict used for Authorization for this URL (+ optional account)."""
    entry = host_entry(base)
    if entry is None:
        return None
    accounts = entry.get("accounts")
    if isinstance(accounts, dict) and accounts:
        wanted = resolve_account_id(base, account)
        if wanted and isinstance(accounts.get(wanted), dict):
            return accounts[wanted]
        active = entry.get("active_account")
        if isinstance(active, str) and isinstance(accounts.get(active), dict):
            return accounts[active]
        for tokens in accounts.values():
            if isinstance(tokens, dict) and tokens.get("access_token"):
                return tokens
        return None
    if entry.get("access_token"):
        return entry
    return None


def slot_account(entry: dict, base: str, account: str | None = None, refresh_token: str | None = None) -> str | None:
    """The account key in a multi-account entry that `token_slot` would use, or that holds `refresh_token`."""
    accounts = entry.get("accounts")
    if not isinstance(accounts, dict) or not accounts:
        return None
    if refresh_token:
        for user_id, tokens in accounts.items():
            if isinstance(tokens, dict) and tokens.get("refresh_token") == refresh_token:
                return user_id
    wanted = resolve_account_id(base, account) or entry.get("active_account")
    if isinstance(wanted, str) and isinstance(accounts.get(wanted), dict):
        return wanted
    if len(accounts) == 1:
        return next(iter(accounts))
    return None


def write_token_slot(base: str, tokens: dict, account: str | None = None, spent: str | None = None) -> None:
    """Update tokens for one account, keeping the multi-account shape and the active account.

    `spent` is the refresh token these tokens replace; it finds the account that was refreshed.
    """
    with credentials_lock():
        data = load_credentials()
        entry = data.get(base)
        if isinstance(entry, dict) and isinstance(entry.get("accounts"), dict) and entry["accounts"]:
            wanted = slot_account(entry, base, account, spent)
            if wanted is None:
                # Several accounts and none identifiable: replacing the entry would sign out the rest.
                raise OSError(f"cannot tell which saved account to update for {base}; run cadri login")
            accounts = dict(entry["accounts"])
            previous = accounts.get(wanted) if isinstance(accounts.get(wanted), dict) else {}
            accounts[wanted] = {**previous, **tokens}
            active = entry.get("active_account") if entry.get("active_account") in accounts else wanted
            data[base] = {**entry, "accounts": accounts, "active_account": active}
        else:
            data[base] = tokens
        save_credentials(data)


def save_login(base: str, tokens: dict, identity: dict | None = None) -> None:
    """Persist a fresh sign-in. With identity, store under that account and activate it."""
    user_id = identity.get("user_id") if isinstance(identity, dict) else None
    if not isinstance(user_id, str) or not user_id:
        update_entry(base, tokens)
        return
    with credentials_lock():
        data = load_credentials()
        entry = data.get(base)
        accounts: dict = {}
        if isinstance(entry, dict) and isinstance(entry.get("accounts"), dict):
            accounts = dict(entry["accounts"])
        elif isinstance(entry, dict) and entry.get("access_token"):
            # Legacy single-slot credentials lose their unnamed home when a named account lands.
            pass
        accounts[user_id] = {
            **tokens,
            "user_id": user_id,
            "email": identity.get("email") if identity else None,
            "org_id": identity.get("org_id") if identity else None,
        }
        data[base] = {"active_account": user_id, "accounts": accounts}
        save_credentials(data)
    remember_account(base, identity or {"user_id": user_id})


def fetch_identity(base: str, tokens: dict, timeout: float = 10) -> dict | None:
    access = tokens.get("access_token")
    if not isinstance(access, str) or not access:
        return None
    request = urllib.request.Request(
        f"{base}/api/me",
        headers={
            "Accept": "application/json",
            "Authorization": f"Bearer {access}",
            **plugin_version.headers(),
        },
        method="GET",
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = parse_json(response.read())
    except (OSError, urllib.error.HTTPError, ValueError):
        return None
    user_id, org_id = body.get("user_id"), body.get("org_id")
    if not isinstance(user_id, str) or not isinstance(org_id, str):
        return None
    return {"user_id": user_id, "org_id": org_id, "email": body.get("email")}


def post_json(url: str, body: dict, timeout: float) -> tuple[int, dict]:
    """POST JSON and return (status, parsed body); HTTP errors are returned, not raised."""
    request = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={
            "Content-Type": "application/json",
            "Accept": "application/json",
            **plugin_version.headers(),
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, parse_json(response.read())
    except urllib.error.HTTPError as exc:
        return exc.code, parse_json(exc.read())


def parse_json(raw: bytes) -> dict:
    try:
        data = json.loads(raw or b"{}")
    except json.JSONDecodeError:
        return {}
    return data if isinstance(data, dict) else {}


def token_entry(body: dict, previous: dict | None = None) -> dict | None:
    access = body.get("access_token")
    expires_at = body.get("expires_at")
    refresh = body.get("refresh_token") or (previous or {}).get("refresh_token")
    if not isinstance(access, str) or not access or not isinstance(expires_at, (int, float)):
        return None
    return {"access_token": access, "refresh_token": refresh, "expires_at": expires_at}


def fresh(entry: dict | None) -> bool:
    expires_at = entry.get("expires_at") if isinstance(entry, dict) else None
    return isinstance(expires_at, (int, float)) and expires_at - time.time() > REFRESH_MARGIN_SECONDS


REFRESHED = "refreshed"
REJECTED = "rejected"
UNREACHABLE = "unreachable"
BUSY = "busy"


def refresh_once(base: str, entry: dict, timeout: float, account: str | None = None) -> tuple[str, dict | None, str]:
    """Refresh `entry` with every other process on this machine in line.

    Returns (outcome, tokens, detail). REFRESHED carries the tokens to use, which may be
    ones another process saved while this one waited. REJECTED means the server refused
    the refresh token, UNREACHABLE that it could not be asked, BUSY that another process
    held the lock for longer than `timeout`.
    """
    try:
        with credentials_lock(timeout=timeout + 1):
            current = token_slot(base, account=account)
            if isinstance(current, dict) and current.get("access_token"):
                if current.get("access_token") != entry.get("access_token") and fresh(current):
                    return REFRESHED, current, "saved by another process"
                entry = current
            refresh = entry.get("refresh_token")
            if not isinstance(refresh, str) or not refresh:
                return REJECTED, None, "no refresh token"
            try:
                status, body = post_json(f"{base}/auth/refresh", {"refresh_token": refresh}, timeout)
            except (OSError, ValueError) as exc:
                return UNREACHABLE, None, str(exc)
            refreshed = token_entry(body, entry) if status == 200 else None
            if refreshed is None:
                return (UNREACHABLE if status >= 500 else REJECTED), None, f"HTTP {status}"
            try:
                write_token_slot(base, refreshed, account=account, spent=refresh)
            except OSError as exc:
                print(f"cadri: could not save refreshed credentials: {exc}", file=sys.stderr)
            return REFRESHED, refreshed, ""
    except LockTimeout:
        return BUSY, None, "another Cadri process is refreshing"


def refresh_entry(base: str, entry: dict, timeout: float, account: str | None = None) -> dict | None:
    from . import health

    outcome, tokens, detail = refresh_once(base, entry, timeout, account=account)
    if outcome == REFRESHED:
        return tokens
    if outcome == BUSY:
        print(f"cadri: {detail}; using the saved token", file=sys.stderr)
    elif detail == "no refresh token":
        print("cadri: no refresh token; run cadri login", file=sys.stderr)
    elif not detail.startswith("HTTP "):
        print(f"cadri: {plugin_version.note(f'could not refresh credentials: {detail}')}", file=sys.stderr)
        health.report(base, "refresh", None, "network")
    else:
        status = int(detail.removeprefix("HTTP "))
        print(
            f"cadri: {plugin_version.note(f'credential refresh failed ({status}); run cadri login')}",
            file=sys.stderr,
        )
        health.report(base, "refresh", status, "server_error" if status >= 500 else "refresh_failed")
    return None


def stored_access_token(base: str, timeout: float, account: str | None = None) -> str | None:
    entry = token_slot(base, account=account)
    if not isinstance(entry, dict):
        return None
    token = entry.get("access_token")
    if not isinstance(token, str) or not token:
        return None
    expires_at = entry.get("expires_at")
    if isinstance(expires_at, (int, float)) and expires_at - time.time() <= REFRESH_MARGIN_SECONDS:
        refreshed = refresh_entry(base, entry, timeout, account=account)
        if refreshed is not None:
            return refreshed["access_token"]
        # Another process may have refreshed while this one failed or waited.
        latest = token_slot(base, account=account)
        if isinstance(latest, dict) and isinstance(latest.get("access_token"), str) and latest["access_token"]:
            return latest["access_token"]
    return token


def auth_headers(base: str, refresh_timeout: float = 5, account: str | None = None) -> dict[str, str]:
    headers = plugin_version.headers()
    token = os.environ.get("CADRI_API_TOKEN") or stored_access_token(base, refresh_timeout, account=account)
    if token:
        headers["Authorization"] = f"Bearer {token}"
    return headers


OK = "ok"
MISSING = "missing"
EXPIRED = "expired"
OFFLINE = "offline"


def check(base: str, timeout: float, account: str | None = None) -> str:
    """OK, MISSING (never signed in), EXPIRED (refresh refused), or OFFLINE (could not ask)."""
    if os.environ.get("CADRI_API_TOKEN"):
        return OK
    entry = token_slot(base, account=account)
    if not isinstance(entry, dict) or not entry.get("access_token"):
        return MISSING
    expires_at = entry.get("expires_at")
    if not isinstance(expires_at, (int, float)) or expires_at - time.time() > REFRESH_MARGIN_SECONDS:
        return OK
    refresh = entry.get("refresh_token")
    if not isinstance(refresh, str) or not refresh:
        return EXPIRED if expires_at <= time.time() else OK
    outcome, _, _ = refresh_once(base, entry, timeout, account=account)
    if outcome == REJECTED:
        return EXPIRED
    if outcome == UNREACHABLE:
        return OFFLINE
    # BUSY: the process holding the lock is refreshing this same token.
    return OK


def me_status(base: str, timeout: float = 10, account: str | None = None) -> tuple[int, dict]:
    """GET /api/me with the active bearer token. Network failures raise."""
    headers = auth_headers(base, refresh_timeout=timeout, account=account)
    request = urllib.request.Request(
        f"{base}/api/me",
        headers={"Accept": "application/json", **headers},
        method="GET",
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, parse_json(response.read())
    except urllib.error.HTTPError as exc:
        return exc.code, parse_json(exc.read())


def require_organization(base: str, timeout: float = 10, account: str | None = None) -> None:
    """Ensure the saved token carries a Cadri team.

    Device login can succeed before the user names a team. After they create one in
    the browser, a refresh binds that sole membership onto the token.
    """
    if os.environ.get("CADRI_API_TOKEN"):
        return
    try:
        status, body = me_status(base, timeout=timeout, account=account)
    except (OSError, ValueError) as exc:
        raise AuthFailure(f"could not reach {base}: {exc}") from exc
    if status == 200 and isinstance(body.get("org_id"), str) and body["org_id"]:
        return
    if status != 403 or body.get("error") != "no_organization":
        if status in (401, 403):
            raise AuthFailure("auth failed; run cadri login")
        raise AuthFailure(f"could not load account ({status})")
    entry = token_slot(base, account=account)
    if isinstance(entry, dict) and entry.get("refresh_token"):
        refreshed = refresh_entry(base, entry, timeout, account=account)
        if refreshed is not None:
            try:
                status, body = me_status(base, timeout=timeout, account=account)
            except (OSError, ValueError) as exc:
                raise AuthFailure(f"could not reach {base}: {exc}") from exc
            if status == 200 and isinstance(body.get("org_id"), str) and body["org_id"]:
                return
    raise AuthFailure("create your team in the Cadri browser app, then re-run cadri init")


def start_device(base: str, timeout: float = 15) -> dict:
    status, body = post_json(f"{base}/auth/device/start", {}, timeout)
    if status == 404:
        raise SignInUnsupported(f"{base} does not support sign-in; set CADRI_API_TOKEN instead")
    if status != 200 or not isinstance(body.get("device_code"), str):
        raise AuthFailure(f"could not start sign-in ({status}): {body.get('error', 'bad response')}")
    return body


def seconds(value: object, default: float) -> float:
    return float(value) if isinstance(value, (int, float)) and value >= 0 else default


SLOW_DOWN_SECONDS = 5
MULTIPLE_TEAMS = (
    "this account belongs to more than one Cadri team, and the CLI can only use one; "
    "ask an admin of the extra team to remove you on its Team page, then run cadri login again"
)


def poll_device(base: str, device: dict, timeout: float = 15, sleep=time.sleep) -> dict:
    """Wait for the user to approve `device`; return the credentials entry."""
    interval = max(1.0, seconds(device.get("interval"), 5))
    deadline = time.monotonic() + seconds(device.get("expires_in"), 600)
    while time.monotonic() < deadline:
        sleep(interval)
        status, body = post_json(f"{base}/auth/device/token", {"device_code": device["device_code"]}, timeout)
        error = body.get("error")
        if status == 200:
            entry = token_entry(body)
            if entry is None:
                raise AuthFailure("server returned an invalid token response")
            return entry
        if status == 428:
            continue
        if status == 429:
            interval += SLOW_DOWN_SECONDS
            continue
        from . import health

        if error == "expired_token":
            health.report(base, "device_login", status, "device_expired")
            raise AuthFailure("the code expired; run cadri login again")
        if error == "access_denied":
            health.report(base, "device_login", status, "client_error")
            raise AuthFailure("sign-in was denied")
        if error == "multiple_organizations":
            health.report(base, "device_login", status, "client_error")
            raise AuthFailure(MULTIPLE_TEAMS)
        health.report(base, "device_login", status, health.classify(status, body))
        raise AuthFailure(f"unexpected response ({status}): {error or 'no error message'}")
    raise AuthFailure("the code expired; run cadri login again")


def pending_path() -> Path:
    return credentials_path().with_name("pending-login.json")


def pending_login(base: str) -> dict | None:
    """The unexpired sign-in a hook started for `base`, if any."""
    try:
        data = json.loads(pending_path().read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    entry = data.get(base) if isinstance(data, dict) else None
    if not isinstance(entry, dict) or not isinstance(entry.get("expires_at"), (int, float)):
        return None
    return entry if entry["expires_at"] > time.time() + 30 else None


def save_pending(base: str, entry: dict | None) -> None:
    path = pending_path()
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        data = {}
    if not isinstance(data, dict):
        data = {}
    if entry is None:
        data.pop(base, None)
    else:
        data[base] = entry
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}-{os.getpid()}")
    tmp.write_text(json.dumps(data, indent=2), encoding="utf-8")
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)


def begin_background_login(base: str, timeout: float) -> dict:
    """Start a device sign-in for hooks to show; the caller polls it with `finish_background_login`."""
    existing = pending_login(base)
    if existing is not None:
        return existing
    device = start_device(base, timeout)
    url = device.get("verification_uri_complete") or device.get("verification_uri")
    entry = {
        "device_code": device["device_code"],
        "user_code": device.get("user_code"),
        "url": url,
        "interval": seconds(device.get("interval"), 5),
        "expires_at": time.time() + seconds(device.get("expires_in"), 600),
    }
    save_pending(base, entry)
    return entry


def finish_background_login(base: str, entry: dict) -> bool:
    """Poll a pending sign-in to the end. Returns whether credentials were saved.

    Every session's hook may ask for this; only the first poller runs.
    """
    from .state import LockTimeout, locked

    device = {
        "device_code": entry["device_code"],
        "interval": entry.get("interval", 5),
        "expires_in": max(0.0, entry["expires_at"] - time.time()),
    }
    try:
        with locked(pending_path().with_name("pending-login.lock"), timeout=0):
            try:
                credentials = poll_device(base, device)
            except (AuthFailure, OSError, ValueError) as exc:
                print(f"cadri: background sign-in ended: {exc}", file=sys.stderr)
                save_pending(base, None)
                return False
            identity = fetch_identity(base, credentials)
            save_login(base, credentials, identity)
            save_pending(base, None)
            return True
    except LockTimeout:
        return False
