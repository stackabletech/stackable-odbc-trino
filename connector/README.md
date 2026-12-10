# Stackable Trino, Power Query Custom Connector

A Power Query custom connector (`.mez`) that lets Power BI Desktop query Trino
through the Stackable ODBC driver, DirectQuery included.

## What it does

Power BI can already reach any ODBC driver through its generic ODBC source.
This connector gives Trino its own entry in the **Get Data** dialog and tells
Power BI how to generate SQL that Trino accepts:

- **LIMIT/OFFSET** instead of TOP N
- **CAST** instead of CONVERT
- **Double-quote identifiers** instead of square brackets
- Reports full SQL-92 conformance, so Power BI folds filters, sorts,
  aggregations and joins into the query it sends rather than computing them
  locally

## Prerequisites

- Power BI Desktop, which is Windows only
- The `stackable_odbc_trino` ODBC driver registered on the same machine. See
  [`packaging/README.md`](../packaging/README.md#windows-x86_64).

## Installing

The `.mez` ships in the Windows release archive and is also published on its
own. For the install steps see
[`packaging/README.md`](../packaging/README.md#power-bi-custom-connector-windows-only).

## OAuth 2.0 sign-in

Besides a username and password, the connector can sign in through your
identity provider. Power BI opens the provider's sign-in page in its own
window, the connector exchanges the result for an access token (authorization
code flow with PKCE, RFC 7636), and the driver sends that token to Trino.
Power BI stores the tokens and refreshes the access token when it expires.

### The connection dialog

Two fields, below **Advanced options** in the dialog, configure it:

| Field | What to enter |
|---|---|
| **OAuth issuer URL** | The identity provider's issuer, for example `https://idp.example.com`. It must start with `https://`. |
| **OAuth client ID** | The client registered for Power BI at the identity provider. |

Fill both only if you sign in with **OAuth 2.0 sign-in**, and choose that
option when Power BI asks for credentials. Choosing it with either field empty
fails with "OAuth 2.0 sign-in needs both 'OAuth issuer URL' and 'OAuth client
ID' in the connection dialog." Under **Basic** or **Anonymous** both fields are
ignored and never reach the driver.

Leave **User** empty under OAuth. The token names the identity, and a **User**
that differs from it is refused by Trino as an impersonation request.

The connector reads `<issuer>/.well-known/openid-configuration` (OpenID Connect
Discovery) to find the authorization and token endpoints, so the identity
provider has to publish that document, and its `issuer` value has to match the
URL entered here. A trailing `/` on either side is ignored. Both endpoints it
names must use `https://` as well.

The issuer URL and the client ID are part of the data source, so a report
signed in against one identity provider keeps its own stored credentials, and
changing either field makes Power BI ask for credentials again.

### What the identity provider needs

Ask the identity provider's administrator for a client set up like this:

- **A public client**, without a client secret. The `.mez` is a zip file that
  anybody with the connector can open, so it cannot keep a secret. PKCE takes
  the secret's place.
- **Redirect URI** `https://oauth.powerbi.com/views/oauthredirect.html`, which
  is fixed by Power BI.
- **PKCE** with the `S256` method.
- **Access tokens whose `aud` claim contains the client ID Trino's own OAuth
  2.0 authentication is configured with**
  (`http-server.authentication.oauth2.client-id`). Trino refuses a token
  addressed to another audience.
- **The scopes `openid` and `offline_access`.** The connector requests
  `openid offline_access`, and the provider must allow both, since the refresh
  token is what lets Power BI renew the access token without a new sign-in.

Trino itself has to accept the provider's tokens, which is Trino's OAuth 2.0
authentication configured against the same issuer.

### Certificates

The sign-in requests go from Power BI Desktop straight to the identity
provider, so **Windows** has to trust the identity provider's TLS certificate.
If it is signed by an internal certificate authority, add that authority to the
Windows certificate store. The connector's **CA certificate** option applies
only to the driver's connection to Trino, not to the sign-in.

### Behaviour worth knowing

Measured with Keycloak as the identity provider in front of Trino:

- **Trino also accepted a token with no `aud` claim at all.** A token naming a
  different audience was refused, but a missing one was not, so do not rely on
  the audience check alone to keep other clients' tokens out.
- **Ending a user's sessions in Keycloak did not revoke Power BI's refresh
  token.** Power BI kept refreshing until the user's consent for the client, or
  their offline sessions, were removed. After that the next refresh fails with
  an `[invalid_grant]` error, and signing in again with **Sign in as different
  user** works.

Other identity providers may behave differently on both points.

## Building

On Linux, or anywhere with `zip`:

```bash
./connector/build.sh
```

Output: `connector/bin/StackableTrinoODBC.mez`

On Windows with the Power Query SDK (a VS Code extension):

1. Open the `connector/` folder in VS Code
2. Install the "Power Query SDK" extension
3. Ctrl+Shift+B → "MakePQX"

## Developing

[`DEVELOPING.md`](DEVELOPING.md) covers the project layout, the connector's
configuration settings, regenerating the icons, and how to verify query
folding.
