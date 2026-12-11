#!/usr/bin/env python3
"""Trino's interactive OAuth 2.0 external authentication, end to end.

Requires the `oauth` profile: `./integration-tests/setup.sh --profile oauth`.

**This suite cannot use pyodbc**, which passes `SQL_DRIVER_NOPROMPT`
unconditionally. It loads the driver with ctypes and passes
`SQL_DRIVER_COMPLETE` itself. See "The OAuth 2.0 flow" in `AGENTS.md`.

The browser is `oauth_browser.py`, installed as a PATH-shadowed `xdg-open`
because `open` 5.4.0 runs `xdg-open` first and unconditionally and ignores
`$BROWSER`. See that file for why it always exits 0.

`OAUTH2_LOGINS` in `src/backend.rs` caches one login per
`(secure, host, port, user)` for the life of the process. A scenario expecting a
*failure* takes an entry of its own by naming a distinct `User`. One expecting a
successful connect cannot: Trino refuses a `User` disagreeing with the token as
an impersonation attempt, so those use the identity provider's own user or none
at all and are served from the cache. Reusing a key is also how the cache itself
is asserted.

Usage:
    python3 integration-tests/suites/test_oauth.py [path/to/libstackable_odbc_trino.so]
"""

import base64
import ctypes
import hashlib
import http.cookiejar
import json
import os
import re
import secrets
import shlex
import ssl
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from harness import Results, Stack  # noqa: E402
from oauth_browser import login_form_action  # noqa: E402
from odbc_abi import (  # noqa: E402
    SQL_ATTR_ODBC_VERSION,
    SQL_DRIVER_COMPLETE,
    SQL_DRIVER_NOPROMPT,
    SQL_ERROR,
    SQL_HANDLE_DBC,
    SQL_HANDLE_ENV,
    SQL_HANDLE_STMT,
    SQL_NTS,
    SQL_NULL_HANDLE,
    SQL_OV_ODBC3,
    SQL_SUCCESS,
    SQL_SUCCESS_WITH_INFO,
    diag_message,
    load,
    read_wide_info,
    sqlstate,
    w,
)

# SQLGetInfo's SQL_USER_NAME, which the driver answers from Trino's own
# `current_user` rather than from the connection string.
SQL_USER_NAME = 47

# SQLGetData C type, for reading `current_user` back as text.
SQL_C_CHAR = 1

# SQLSTATE 28000, "invalid authorization specification", which is what every
# failed authentication in this suite must report.
INVALID_AUTH_SPEC = "28000"

R = Results("oauth")

SUITES_DIR = os.path.dirname(os.path.abspath(__file__))

# Long enough for a real login, short enough that a broken browser fails the
# suite in seconds rather than waiting out the driver's 300 second default.
LOGIN_BUDGET_SECONDS = 30
# The abandoned-login scenario. Small, because the assertion is that the budget
# is what ends the wait.
ABANDON_BUDGET_SECONDS = 5

# A name the coordinator's certificate carries, so Jetty selects it on SNI. See
# the note in test_tls.py.
NAMED = "localhost"

IMPOSTOR = "impostor"

# Power BI's own redirect URI, which is what the `powerbi` Keycloak client
# registers. The browser never reaches it here: the authorization `code` is read
# off the Location header of the redirect that points at it.
POWERBI_CLIENT = "powerbi"
POWERBI_REDIRECT = "https://oauth.powerbi.com/views/oauthredirect.html"


class _StopAtRedirectUri(urllib.request.HTTPRedirectHandler):
    """Refuses to follow the redirect to Power BI's redirect URI.

    Following it would fetch a page on the public internet. The refusal surfaces
    as an `HTTPError` whose headers carry the `Location` with the `code`.
    """

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        if newurl.startswith(POWERBI_REDIRECT):
            return None
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def decode_jwt_payload(token):
    """The claims of a JWT, unverified: the test reads them, Trino verifies."""
    part = token.split(".")[1]
    return json.loads(base64.urlsafe_b64decode(part + "=" * (-len(part) % 4)))


def audience(claims):
    aud = claims.get("aud")
    return [aud] if isinstance(aud, str) else (aud or [])


def pkce_authorization_code(stack, verifier, scope="openid"):
    """Run the authorization request as Power BI would, and return the `code`.

    The login form is completed with the realm user, using the form logic from
    `oauth_browser.py`. The redirect to Power BI is not followed.
    """
    challenge = (
        base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest())
        .rstrip(b"=")
        .decode()
    )
    query = urllib.parse.urlencode(
        {
            "client_id": POWERBI_CLIENT,
            "response_type": "code",
            "redirect_uri": POWERBI_REDIRECT,
            "scope": scope,
            "state": secrets.token_urlsafe(8),
            "code_challenge": challenge,
            "code_challenge_method": "S256",
        }
    )
    op = urllib.request.build_opener(
        urllib.request.HTTPSHandler(
            context=ssl.create_default_context(cafile=stack.get("CA_CERT"))
        ),
        urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()),
        _StopAtRedirectUri(),
    )

    def send(url, data=None):
        req = urllib.request.Request(
            url,
            data=urllib.parse.urlencode(data).encode() if data else None,
            headers={"User-Agent": "stackable-odbc-trino-test-browser"},
        )
        try:
            with op.open(req, timeout=30) as resp:
                return resp.status, resp.geturl(), resp.read().decode("utf-8", "replace"), {}
        except urllib.error.HTTPError as e:
            return e.code, e.geturl(), e.read().decode("utf-8", "replace"), dict(e.headers)

    issuer = stack.get("KEYCLOAK_ISSUER")
    status, page_url, page, _headers = send(f"{issuer}/protocol/openid-connect/auth?{query}")
    if status != 200:
        raise RuntimeError(f"authorization request answered HTTP {status}: {page[:200]!r}")
    action = login_form_action(page, page_url)
    if action is None:
        raise RuntimeError(f"no login form at {page_url}")
    status, _url, _page, headers = send(
        action,
        {
            "username": stack.get("KEYCLOAK_USER"),
            "password": stack.get("KEYCLOAK_PASSWORD"),
            "credentialId": "",
        },
    )
    location = headers.get("Location", "")
    if not location.startswith(POWERBI_REDIRECT):
        raise RuntimeError(f"login answered HTTP {status} with no redirect to Power BI")
    params = urllib.parse.parse_qs(urllib.parse.urlparse(location).query)
    if "code" not in params:
        raise RuntimeError(f"redirect carries no code: {sorted(params)}")
    return params["code"][0]


def token_request(stack, fields):
    """POST to the token endpoint and return the JSON answer."""
    ctx = ssl.create_default_context(cafile=stack.get("CA_CERT"))
    req = urllib.request.Request(
        f"{stack.get('KEYCLOAK_ISSUER')}/protocol/openid-connect/token",
        data=urllib.parse.urlencode(fields).encode(),
    )
    with urllib.request.urlopen(req, timeout=30, context=ctx) as resp:
        return json.load(resp)


def pkce_token(stack, scope="openid"):
    """A Power BI style token response: authorization code + S256 PKCE, no secret."""
    verifier = secrets.token_urlsafe(48)
    code = pkce_authorization_code(stack, verifier, scope)
    return token_request(
        stack,
        {
            "grant_type": "authorization_code",
            "client_id": POWERBI_CLIENT,
            "code": code,
            "redirect_uri": POWERBI_REDIRECT,
            "code_verifier": verifier,
        },
    )


def compose_admin_password():
    """The Keycloak bootstrap admin's password, read from compose.yaml."""
    path = os.path.join(os.path.dirname(SUITES_DIR), "stack", "compose.yaml")
    with open(path, encoding="utf-8") as f:
        m = re.search(r"KC_BOOTSTRAP_ADMIN_PASSWORD:\s*(\S+)", f.read())
    if not m:
        raise RuntimeError("no KC_BOOTSTRAP_ADMIN_PASSWORD in compose.yaml")
    return m.group(1).strip("\"'")


class KeycloakAdmin:
    """Just enough of Keycloak's admin REST API to take a mapper off a client."""

    def __init__(self, stack):
        self.ctx = ssl.create_default_context(cafile=stack.get("CA_CERT"))
        issuer = stack.get("KEYCLOAK_ISSUER")
        self.base = issuer.replace("/realms/", "/admin/realms/")
        master = issuer.rsplit("/realms/", 1)[0] + "/realms/master"
        body = urllib.parse.urlencode(
            {
                "grant_type": "password",
                "client_id": "admin-cli",
                "username": "kcadmin",
                "password": compose_admin_password(),
            }
        ).encode()
        req = urllib.request.Request(f"{master}/protocol/openid-connect/token", data=body)
        with urllib.request.urlopen(req, timeout=30, context=self.ctx) as resp:
            self.token = json.load(resp)["access_token"]

    def call(self, method, path, payload=None):
        req = urllib.request.Request(
            self.base + path,
            method=method,
            data=json.dumps(payload).encode() if payload is not None else None,
            headers={
                "Authorization": f"Bearer {self.token}",
                "Content-Type": "application/json",
            },
        )
        with urllib.request.urlopen(req, timeout=30, context=self.ctx) as resp:
            raw = resp.read()
            return json.loads(raw) if raw else None

    def client(self, client_id):
        found = self.call("GET", "/clients?clientId=" + urllib.parse.quote(client_id))
        if not found:
            raise RuntimeError(f"Keycloak has no client {client_id!r}")
        return found[0]


def canonical_audience_mapper():
    """The `powerbi` client's audience mapper exactly as realm-trino.json defines
    it, which is what a restore must put back."""
    path = os.path.join(os.path.dirname(SUITES_DIR), "stack", "keycloak", "realm-trino.json")
    with open(path, encoding="utf-8") as f:
        realm = json.load(f)
    client = next(c for c in realm["clients"] if c["clientId"] == POWERBI_CLIENT)
    return next(m for m in client["protocolMappers"] if m["name"] == "trino-audience")


def reset_audience_mappers(admin, base, wanted):
    """Make `wanted` the only audience mapper on the client.

    Deletes every audience mapper that is there (a leftover included), then
    posts `wanted`. A failed DELETE does not stop the POST, so a restore still
    runs when the listing or a delete misbehaves; the first error is raised
    afterwards.
    """
    first_error = None
    try:
        for m in admin.call("GET", base) or []:
            if m.get("protocolMapper") == "oidc-audience-mapper":
                try:
                    admin.call("DELETE", f"{base}/{m['id']}")
                except Exception as e:  # noqa: BLE001
                    first_error = first_error or e
    except Exception as e:  # noqa: BLE001
        first_error = e
    try:
        admin.call("POST", base, wanted)
    except Exception as e:  # noqa: BLE001
        first_error = first_error or e
    if first_error:
        raise first_error


class Shim:
    """The fake browser, installed as a PATH-shadowed `xdg-open`.

    Shadowing PATH rather than setting `$BROWSER` is required: `open` 5.4.0
    ignores `$BROWSER` and runs `xdg-open` first, and on a machine with a
    desktop session `xdg-open` dispatches to `gio`, which opens a real browser.

    The driver runs in this process, so `Command::new("xdg-open")` resolves
    against this process's own PATH and inherits this process's environment,
    which is how `reset` selects a mode per scenario.
    """

    def __init__(self, generated_dir):
        self.dir = os.path.join(generated_dir, "oauth-browser")
        self.record = os.path.join(self.dir, "record.jsonl")
        os.makedirs(self.dir, exist_ok=True)

        shim = os.path.join(self.dir, "xdg-open")
        browser = shlex.quote(os.path.join(SUITES_DIR, "oauth_browser.py"))
        with open(shim, "w", encoding="utf-8") as f:
            f.write(
                "#!/usr/bin/env bash\n"
                "# Written by test_oauth.py. `open::that` runs xdg-open first and\n"
                "# unconditionally, so shadowing it on PATH is what makes the test\n"
                "# browser deterministic.\n"
                f'exec python3 {browser} "$@"\n'
            )
        os.chmod(shim, 0o755)

        os.environ["PATH"] = self.dir + os.pathsep + os.environ["PATH"]
        os.environ["ODBC_TEST_OAUTH_RECORD"] = self.record

    def reset(self, mode):
        """Clear the record and select a mode, so launches are per scenario."""
        if os.path.exists(self.record):
            os.remove(self.record)
        os.environ["ODBC_TEST_OAUTH_MODE"] = mode

    def launches(self):
        if not os.path.exists(self.record):
            return []
        with open(self.record, encoding="utf-8") as f:
            return [json.loads(line) for line in f if line.strip()]

    def outcomes(self):
        return [e.get("outcome") for e in self.launches()]

    def failures(self):
        """Launches that reported an error, so a broken browser is named rather
        than surfacing as an unexplained timeout."""
        return [e for e in self.launches() if e.get("outcome") == "error"]


def odbc_connect(lib, conn_str, completion=SQL_DRIVER_COMPLETE):
    """Allocate an environment and connection, then SQLDriverConnectW.

    Returns (ret, env, dbc). The handles come back even on failure, because the
    diagnostic lives on the connection handle.
    """
    env = ctypes.c_void_p()
    lib.SQLAllocHandle(SQL_HANDLE_ENV, SQL_NULL_HANDLE, ctypes.byref(env))
    lib.SQLSetEnvAttr(env, SQL_ATTR_ODBC_VERSION, ctypes.c_void_p(SQL_OV_ODBC3), 0)
    dbc = ctypes.c_void_p()
    lib.SQLAllocHandle(SQL_HANDLE_DBC, env, ctypes.byref(dbc))

    conn_w, _keep = w(conn_str)
    ret = lib.SQLDriverConnectW(dbc, None, conn_w, SQL_NTS, None, 0, None, completion)
    return ret, env, dbc


def disconnect(lib, env, dbc):
    lib.SQLDisconnect(dbc)
    lib.SQLFreeHandle(SQL_HANDLE_DBC, dbc)
    lib.SQLFreeHandle(SQL_HANDLE_ENV, env)


def diagnostic(lib, dbc):
    """The connection's SQLSTATE and message, for a failure detail."""
    return f"{sqlstate(lib, SQL_HANDLE_DBC, dbc)}: {diag_message(lib, SQL_HANDLE_DBC, dbc)}"


def check_connected(lib, dbc, ret, label):
    """Assert a connect succeeded, naming the diagnostic only when it did not.

    `Results.check` prints whatever detail it is given either way, so passing
    the diagnostic unconditionally decorates every passing line with an empty
    `: :`.
    """
    ok = ret in (SQL_SUCCESS, SQL_SUCCESS_WITH_INFO)
    return R.check(label, ok, "" if ok else diagnostic(lib, dbc))


def scalar(lib, dbc, sql):
    """The first column of the first row, as a str, or None."""
    stmt = ctypes.c_void_p()
    lib.SQLAllocHandle(SQL_HANDLE_STMT, dbc, ctypes.byref(stmt))
    try:
        sql_w, _keep = w(sql)
        if lib.SQLExecDirectW(stmt, sql_w, SQL_NTS) not in (
            SQL_SUCCESS,
            SQL_SUCCESS_WITH_INFO,
        ):
            return None
        if lib.SQLFetch(stmt) not in (SQL_SUCCESS, SQL_SUCCESS_WITH_INFO):
            return None
        buf = ctypes.create_string_buffer(256)
        ind = ctypes.c_int64(0)
        if lib.SQLGetData(
            stmt,
            1,
            SQL_C_CHAR,
            ctypes.cast(buf, ctypes.c_void_p),
            256,
            ctypes.byref(ind),
        ) not in (SQL_SUCCESS, SQL_SUCCESS_WITH_INFO):
            return None
        return buf.value.decode("utf-8", "replace")
    finally:
        lib.SQLFreeHandle(SQL_HANDLE_STMT, stmt)


def oauth_conn(stack, **overrides):
    """An `ExternalAuthentication` connection string.

    `User` and `Password` are removed: under an interactive login the identity
    provider decides the user, and the driver leaves `X-Trino-User` off
    entirely. A scenario needing its own login in `OAUTH2_LOGINS` passes a
    `User`, which is part of that cache's key.
    """
    params = {
        "Host": NAMED,
        "User": None,
        "Password": None,
        "ExternalAuthentication": "true",
        "ExternalAuthenticationTimeout": str(LOGIN_BUDGET_SECONDS),
    }
    params.update(overrides)
    return stack.conn_str(**params)


def scenario_one_login_serves_many_connections(lib, stack, shim):
    """The end-to-end flow, and the login cache.

    Three connections on one key must produce exactly one browser launch. The
    client caches the token in the `Arc<OAuth2State>` behind an `Auth`, and this
    driver builds a `Client` per connection, so without `OAUTH2_LOGINS` a pool
    warming three connections would open three browsers.

    The open connections are handed back so the next scenario can reuse the key
    without a login of its own.
    """
    shim.reset("login")
    opened = []
    for i in range(3):
        t0 = time.monotonic()
        ret, env, dbc = odbc_connect(lib, oauth_conn(stack))
        opened.append((env, dbc))
        ok = check_connected(
            lib,
            dbc,
            ret,
            f"connection {i + 1} of 3 authenticates interactively  "
            f"({time.monotonic() - t0:.1f}s)",
        )
        if not ok:
            for failure in shim.failures():
                R.bad("the browser reported", failure.get("error", ""))
            for env, dbc in opened:
                disconnect(lib, env, dbc)
            return []

    R.check(
        "exactly one browser launch serves three connections",
        len(shim.launches()) == 1,
        f"{len(shim.launches())} launches recorded: {shim.outcomes()}",
    )
    return opened


def scenario_the_token_supplies_the_user(lib, stack, shim, opened):
    """`X-Trino-User` is left off entirely and Trino resolves the user from the
    token. Reusing the previous scenario's key also asserts the login cache: no
    second browser may be launched."""
    if not opened:
        R.skip(
            "the token supplies the session user",
            "the interactive connection did not succeed",
        )
        return
    _env, dbc = opened[0]
    user = scalar(lib, dbc, "SELECT current_user")
    R.check(
        "the session user comes from the token, with no X-Trino-User sent",
        user == stack.get("TRINO_USER"),
        f"current_user is {user!r}, expected {stack.get('TRINO_USER')!r}",
    )
    R.check(
        "reusing the login opened no second browser",
        len(shim.launches()) == 1,
        f"{len(shim.launches())} launches recorded",
    )


def scenario_a_matching_user_is_honoured(lib, stack, shim):
    """A `User` equal to what the identity provider's mapping produces is
    harmless, so naming it must not fail the connection.

    Its own entry in `OAUTH2_LOGINS`, since the key carries the user and the
    first scenario connected with none.
    """
    shim.reset("login")
    ret, env, dbc = odbc_connect(lib, oauth_conn(stack, User=stack.get("TRINO_USER")))
    try:
        if not check_connected(
            lib, dbc, ret, "a User matching the token's identity is accepted"
        ):
            return
        user = scalar(lib, dbc, "SELECT current_user")
        R.check(
            "the session runs as that same user",
            user == stack.get("TRINO_USER"),
            f"current_user is {user!r}",
        )
    finally:
        disconnect(lib, env, dbc)


def scenario_a_disagreeing_user_is_refused(lib, stack, shim):
    """A `User` that disagrees with the token's identity is an impersonation
    request, and Trino refuses it.

    This is the behaviour that made `User` optional under
    `ExternalAuthentication`: Trino takes the session user from the
    authenticated identity when the header is absent, and puts a header that
    disagrees through `checkCanImpersonateUser`. Trino's default system access
    control denies that, so an operator obliged to invent a `User` gets the
    connection refused for their own account.
    """
    shim.reset("login")
    ret, env, dbc = odbc_connect(lib, oauth_conn(stack, User=IMPOSTOR))
    try:
        state = sqlstate(lib, SQL_HANDLE_DBC, dbc)
        message = diag_message(lib, SQL_HANDLE_DBC, dbc)
        refused = ret == SQL_ERROR
        R.check(
            "a User disagreeing with the token is refused",
            refused,
            # Shown only on failure: connecting means the session is running as
            # somebody the application never authenticated as.
            "" if refused else f"returned {ret}, so the impersonation was granted",
        )
        R.check(
            "the refusal reports 28000",
            state == INVALID_AUTH_SPEC,
            f"state is {state!r}: {message}",
        )
        R.check(
            "the diagnostic names the impersonation",
            "impersonate" in message.lower(),
            f"message is {message!r}",
        )
    finally:
        disconnect(lib, env, dbc)


def scenario_an_abandoned_login_times_out(lib, stack, shim):
    """A login nobody completes ends at `ExternalAuthenticationTimeout`, with
    `28000`.

    The elapsed time is asserted as well as the SQLSTATE: a failure arriving
    after some other budget expired would be the timeout not working, reported
    as though it were.
    """
    shim.reset("noop")
    t0 = time.monotonic()
    ret, env, dbc = odbc_connect(
        lib,
        oauth_conn(
            stack,
            User="abandoned",
            ExternalAuthenticationTimeout=str(ABANDON_BUDGET_SECONDS),
        ),
    )
    elapsed = time.monotonic() - t0
    try:
        state = sqlstate(lib, SQL_HANDLE_DBC, dbc)
        failed = ret == SQL_ERROR
        R.check(
            f"an abandoned login fails the connection  ({elapsed:.1f}s)",
            failed,
            "" if failed else f"returned {ret} with state {state!r}",
        )
        R.check(
            "an abandoned login reports 28000",
            state == INVALID_AUTH_SPEC,
            f"state is {state!r}: {diag_message(lib, SQL_HANDLE_DBC, dbc)}",
        )
        R.check(
            "the login budget is what ended the wait",
            ABANDON_BUDGET_SECONDS - 1 <= elapsed <= ABANDON_BUDGET_SECONDS + 15,
            f"{elapsed:.1f}s against a {ABANDON_BUDGET_SECONDS}s budget",
        )
        presented = shim.outcomes() == ["presented"]
        R.check(
            "the browser was launched and presented the URL",
            presented,
            "" if presented else f"records: {shim.launches()}",
        )
    finally:
        disconnect(lib, env, dbc)


def scenario_a_refused_login_reports_28000(lib, stack, shim):
    """A login the identity provider refuses fails at once, not at the budget.

    Elapsed time is what separates the two failures: a refusal the coordinator
    ignored would still end the connection, just at
    `ExternalAuthenticationTimeout`, and the SQLSTATE alone cannot tell them
    apart.
    """
    shim.reset("deny")
    t0 = time.monotonic()
    ret, env, dbc = odbc_connect(lib, oauth_conn(stack, User="refused"))
    elapsed = time.monotonic() - t0
    try:
        denied = shim.outcomes() == ["denied"]
        if not R.check(
            "the browser delivered a refusal",
            denied,
            "" if denied else f"records: {shim.launches()}",
        ):
            return
        state = sqlstate(lib, SQL_HANDLE_DBC, dbc)
        failed = ret == SQL_ERROR
        R.check(
            f"a refused login fails the connection  ({elapsed:.1f}s)",
            failed,
            "" if failed else f"returned {ret} with state {state!r}",
        )
        R.check(
            "a refused login reports 28000",
            state == INVALID_AUTH_SPEC,
            f"state is {state!r}: {diag_message(lib, SQL_HANDLE_DBC, dbc)}",
        )
        prompt = elapsed < LOGIN_BUDGET_SECONDS - 5
        R.check(
            "the refusal ended the login rather than the budget",
            prompt,
            ""
            if prompt
            else f"{elapsed:.1f}s against a {LOGIN_BUDGET_SECONDS}s budget, so the "
            "coordinator waited the flow out instead of failing it",
        )
    finally:
        disconnect(lib, env, dbc)


def scenario_the_driver_manager_forwards_the_completion(stack, shim):
    """unixODBC passes a non-NOPROMPT *DriverCompletion* through to the driver.

    Every other scenario here loads the driver directly, so nothing else would
    notice a Driver Manager that flattened the argument. This one goes through
    `libodbc.so.2`, which is the path `isql`, Power BI and Excel take. It takes
    no driver path: the connection string carries `Driver`, and the Driver
    Manager is what loads it.

    **The connect succeeding is the whole proof, and no browser launch is
    required for it.** `resolve_auth` refuses `ExternalAuthentication` on the
    prompting flag alone, before `oauth2_auth` is ever consulted, so a connection
    the Driver Manager had marked `SQL_DRIVER_NOPROMPT` would fail here even with
    a token already cached. Which is just as well: unixODBC loads the same `.so`
    this process already has open, so `OAUTH2_LOGINS` is shared with every
    scenario above and a login this identity has performed is served from cache.
    Naming a fresh `User` to force a login is not the way out, because a `User`
    disagreeing with the token is refused as an impersonation attempt.
    """
    try:
        dm = load("libodbc.so.2")
    except OSError as e:
        R.skip(
            "unixODBC forwards the DriverCompletion", f"libodbc.so.2 not loadable: {e}"
        )
        return

    shim.reset("login")
    ret, env, dbc = odbc_connect(dm, oauth_conn(stack))
    try:
        if not check_connected(
            dm, dbc, ret, "unixODBC forwards a non-NOPROMPT DriverCompletion"
        ):
            return
        user = scalar(dm, dbc, "SELECT current_user")
        R.check(
            "the Driver Manager path resolves the same session user",
            user == stack.get("TRINO_USER"),
            f"current_user is {user!r}",
        )
    finally:
        disconnect(dm, env, dbc)


def scenario_noprompt_is_refused(lib, stack, shim):
    """`SQL_DRIVER_NOPROMPT` forbids the prompt an interactive login needs, so
    the connection is refused before any network I/O.

    Needs no identity provider, and belongs beside its opposite: the two
    together are what say the *DriverCompletion* gate is the thing deciding.
    This is also the reason the suite cannot use pyodbc, which passes this value
    unconditionally.
    """
    shim.reset("login")
    ret, env, dbc = odbc_connect(
        lib, oauth_conn(stack, User="noprompt"), completion=SQL_DRIVER_NOPROMPT
    )
    try:
        state = sqlstate(lib, SQL_HANDLE_DBC, dbc)
        message = diag_message(lib, SQL_HANDLE_DBC, dbc)
        refused = ret == SQL_ERROR
        R.check(
            "ExternalAuthentication under SQL_DRIVER_NOPROMPT is refused",
            refused,
            "" if refused else f"returned {ret}",
        )
        R.check(
            "the refusal reports 28000",
            state == INVALID_AUTH_SPEC,
            f"state is {state!r}: {message}",
        )
        R.check(
            "the diagnostic names SQL_DRIVER_NOPROMPT",
            "NOPROMPT" in message,
            f"message is {message!r}",
        )
        no_browser = shim.launches() == []
        R.check(
            "no browser was launched",
            no_browser,
            "" if no_browser else f"records: {shim.launches()}",
        )
    finally:
        disconnect(lib, env, dbc)


def scenario_a_pkce_token_reaches_trino(lib, stack):
    """What Power BI does, minus Power BI: a public client, authorization code
    with S256 PKCE and no secret, then the token as `AccessToken`.

    The connection names no `User`: the token identifies the session user.
    """
    try:
        # Scope as the connector requests it, so a refresh token is issued.
        response = pkce_token(stack, "openid offline_access")
        token = response["access_token"]
    except Exception as e:  # noqa: BLE001 - the IdP half failing is the finding
        R.check("the PKCE flow yields an access token", False, f"{type(e).__name__}: {e}")
        return
    R.ok("the PKCE flow yields an access token")
    claims = decode_jwt_payload(token)
    aud = audience(claims)
    R.check(
        "the token's audience contains the Trino client",
        stack.get("OAUTH_CLIENT_ID") in aud,
        f"aud is {aud!r}",
    )
    R.check(
        "the token was issued to the powerbi client",
        claims.get("azp") == POWERBI_CLIENT,
        f"azp is {claims.get('azp')!r}",
    )
    refresh = response.get("refresh_token")
    R.check("the token response carries a refresh_token", bool(refresh))
    connect_and_check_user(lib, stack, token, "", with_info=True)
    if not refresh:
        return
    try:
        refreshed = token_request(
            stack,
            {
                "grant_type": "refresh_token",
                "client_id": POWERBI_CLIENT,
                "refresh_token": refresh,
            },
        )
    except Exception as e:  # noqa: BLE001
        R.check(
            "a refresh_token exchange with client_id only succeeds",
            False,
            f"{type(e).__name__}: {e}",
        )
        return
    R.ok("a refresh_token exchange with client_id only succeeds")
    new_token = refreshed["access_token"]
    new_aud = audience(decode_jwt_payload(new_token))
    R.check(
        "the refreshed token's audience still contains the Trino client",
        stack.get("OAUTH_CLIENT_ID") in new_aud,
        f"aud is {new_aud!r}",
    )
    connect_and_check_user(lib, stack, new_token, "refreshed ")


def connect_and_check_user(lib, stack, token, which, with_info=False):
    """Connect with `AccessToken` and no `User`, and read the session user."""
    ret, env, dbc = odbc_connect(
        lib,
        stack.conn_str(Host=NAMED, User=None, Password=None, AccessToken=token),
        SQL_DRIVER_NOPROMPT,
    )
    try:
        if not check_connected(lib, dbc, ret, f"the {which}AccessToken with no User connects to Trino"):
            return
        user = scalar(lib, dbc, "SELECT current_user")
        R.check(
            f"the session user comes from the {which}bearer token",
            user == stack.get("TRINO_USER"),
            f"current_user is {user!r}",
        )
        if with_info:
            info_user = read_wide_info(lib, dbc, SQL_USER_NAME)
            R.check(
                "SQL_USER_NAME reports the token's identity, not an empty string",
                info_user == stack.get("TRINO_USER"),
                f"SQL_USER_NAME is {info_user!r}",
            )
    finally:
        disconnect(lib, env, dbc)


def scenario_a_pkce_token_without_trino_audience_is_refused(lib, stack):
    """Trino accepts a token from another client only when `aud` names it. With
    the audience mapper on the `powerbi` client swapped for one naming `account`,
    the token reaches Trino as a 401, which the driver reports as 28000. The
    realm file's mapper is restored afterwards, whatever happens.

    `User` is supplied here only so the connection names the same identity the
    token carries; the refusal is the audience's.
    """
    try:
        admin = KeycloakAdmin(stack)
        client = admin.client(POWERBI_CLIENT)
    except Exception as e:  # noqa: BLE001 - a missing client is the finding
        R.check("the powerbi client is reachable through the admin API", False, f"{type(e).__name__}: {e}")
        return
    base = f"/clients/{client['id']}/protocol-mappers/models"
    canonical = canonical_audience_mapper()
    # The mapper is swapped for one naming another client rather than just
    # removed: with no `aud` claim at all Trino accepts the token (measured), and
    # the contract being pinned is that a token whose audience names somebody
    # else is refused.
    other = {
        "name": "other-audience",
        "protocol": "openid-connect",
        "protocolMapper": "oidc-audience-mapper",
        "consentRequired": False,
        "config": {
            "included.client.audience": "account",
            "access.token.claim": "true",
            "id.token.claim": "false",
        },
    }
    token = None
    try:
        # Heals what an aborted earlier run left behind, then swaps.
        reset_audience_mappers(admin, base, canonical)
        reset_audience_mappers(admin, base, other)
        token = pkce_token(stack)["access_token"]
    except Exception as e:  # noqa: BLE001 - the IdP half failing is the finding
        R.check(
            "a token is obtained with the audience mapper swapped",
            False,
            f"{type(e).__name__}: {e}",
        )
        return
    finally:
        # Unconditional: restores from the realm file's definition, never from
        # what was read live, so a leftover `other-audience` cannot be "restored".
        reset_audience_mappers(admin, base, canonical)
    aud = audience(decode_jwt_payload(token))
    R.check(
        "with the mapper swapped the token's audience omits Trino",
        stack.get("OAUTH_CLIENT_ID") not in aud,
        f"aud is {aud!r}",
    )
    ret, env, dbc = odbc_connect(
        lib,
        stack.conn_str(
            Host=NAMED, User=stack.get("TRINO_USER"), Password=None, AccessToken=token
        ),
        SQL_DRIVER_NOPROMPT,
    )
    try:
        state = sqlstate(lib, SQL_HANDLE_DBC, dbc)
        message = diag_message(lib, SQL_HANDLE_DBC, dbc)
        R.check(
            "a token without the Trino audience is refused",
            ret == SQL_ERROR,
            f"returned {ret}",
        )
        R.check(
            "the refusal reports 28000",
            state == INVALID_AUTH_SPEC,
            f"state is {state!r}: {message}",
        )
        R.check("the diagnostic carries the 401", "401" in message, f"message is {message!r}")
    finally:
        disconnect(lib, env, dbc)


def main():
    stack = Stack.load()
    driver = sys.argv[1] if len(sys.argv) > 1 else stack.get("DRIVER_PATH")
    if not stack.has_profile("oauth"):
        R.skip(
            "the whole suite",
            "profile 'oauth' is not active (setup.sh --profile oauth)",
        )
        return R.summary()

    lib = load(driver)
    shim = Shim(os.path.join(os.path.dirname(SUITES_DIR), "generated"))

    print("\n--- the interactive flow, and the login cache ---")
    opened = scenario_one_login_serves_many_connections(lib, stack, shim)
    scenario_the_token_supplies_the_user(lib, stack, shim, opened)
    for env, dbc in opened:
        disconnect(lib, env, dbc)

    print("\n--- the X-Trino-User trap ---")
    scenario_a_matching_user_is_honoured(lib, stack, shim)
    scenario_a_disagreeing_user_is_refused(lib, stack, shim)

    print("\n--- a login that does not succeed ---")
    scenario_an_abandoned_login_times_out(lib, stack, shim)
    scenario_a_refused_login_reports_28000(lib, stack, shim)

    print("\n--- a Power BI style PKCE token, no browser ---")
    scenario_a_pkce_token_reaches_trino(lib, stack)
    scenario_a_pkce_token_without_trino_audience_is_refused(lib, stack)

    print("\n--- who is allowed to prompt ---")
    scenario_noprompt_is_refused(lib, stack, shim)
    scenario_the_driver_manager_forwards_the_completion(stack, shim)

    return R.summary()


if __name__ == "__main__":
    sys.exit(main())
