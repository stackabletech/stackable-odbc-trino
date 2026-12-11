// Power Query custom connector for Trino via the Stackable ODBC driver.
//
// Enables DirectQuery in PowerBI Desktop against a Trino cluster. Overrides
// SQL generation defaults so PowerBI emits Trino-compatible SQL: LIMIT/OFFSET
// instead of TOP N, double-quote identifiers instead of square brackets, and
// CAST instead of CONVERT.
//
[Version = "0.2.0"]
section StackableTrinoODBC;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

// The ODBC driver name as registered in odbcinst.ini / the Windows registry.
Config_DriverName = "stackable_odbc_trino";

// Connection-string keys reachable through the `options` record.
//
// Every name is a key that src/backend/types/connect_params.rs accepts;
// `connector_options_are_connection_string_keys` in src/lib.rs fails the build
// if one is not, because an option the driver does not recognise is discarded
// at connect and reads as the setting having no effect.
//
// The four keys the driver declares sensitive through
// `Backend::sensitive_connect_keywords` are absent. An option set here is
// stored in the query text inside the .pbix, which is a file people mail to
// each other. AccessToken, ExtraCredentials, ExtraHeaders and ProxyPassword
// therefore stay on the connection string or the data source, where a
// credential store can hold them.
//
// ExternalAuthentication and ExternalAuthenticationTimeout are absent too.
// Power BI calls SQLDriverConnectW with SQL_DRIVER_NOPROMPT, under which the
// driver refuses the interactive login, so the option could only fail.
// `connector_offers_no_option_that_needs_a_prompt` in src/lib.rs keeps them out.
Config_AdvancedOptions = {
    "Source", "ClientTags", "Path", "TimeZone", "Locale", "ClientInfo",
    "TraceToken", "SessionUser", "Roles",
    "TlsVerify", "Certificate", "ClientCertificate",
    "SessionProperties", "ResourceEstimates", "ClientCapabilities", "Encoding",
    "Proxy", "ProxyUser",
    "QueryTimeout", "DisableCompression", "MaxAttempts"
};

// SQL conformance override.
//
// This reports SQL_SC_SQL92_FULL where the driver's own SQLGetInfo answers 0,
// and both are right for their own audience. To an ODBC application the info
// type is a conformance claim, and Trino does not reach even Entry level: its
// CREATE TABLE rejects PRIMARY KEY, UNIQUE, CHECK and REFERENCES, each with a
// SYNTAX_ERROR, and that one requirement rules the level out. Entry level's
// other demand, COMMIT and ROLLBACK, the driver does meet: it reports
// SQL_TC_DML, so the constraint grammar is the whole of the argument. To
// Power Query it is the knob that unlocks SQL generation, and Microsoft's own
// guidance is to turn it up and narrow the specifics elsewhere: "In Power
// Query scenarios, the connector is used in a Read Only mode. Most drivers
// will want to report a SQL_SC_SQL92_FULL compliance level, and override
// specific SQL generation behavior using the SQLGetInfo and SQLGetFunctions
// properties."
//
// SupportsDerivedTable also keys off this: it defaults to false for any
// conformance level below SQL_SC_SQL92_FULL, and derived tables are required
// for many DirectQuery scenarios. It is set explicitly below regardless.
//
// https://learn.microsoft.com/en-us/power-query/odbc-parameters
Config_SqlConformance = ODBC[SQL_SC][SQL_SC_SQL92_FULL]; // 8

// Trino uses LIMIT x OFFSET y syntax.
Config_LimitClauseKind = LimitClauseKind.LimitOffset;

// Let Power Query bind parameters rather than inlining literals.
//
// The driver honours the declared `ParameterType`, so a numeric delivered as
// characters reaches Trino as a decimal instead of a string, and an unbound
// marker is reported rather than silently substituted.
//
// Setting this to `false` adds `SQL_API_SQLBINDPARAMETER = false`, which
// contradicts the driver's own `get_functions` declaration of `BindParameter`.
// An override in this file is for what the driver gets *wrong*. It also routes
// every constant through the `Constant` visitor instead.
Config_UseParameterBindings = true;

// Trino uses single-quote escaping for string literals.
Config_StringLiteralEscapeCharacters = { "'" };

// Trino uses CAST, not CONVERT.
Config_UseCastInsteadOfConvert = true;

// Enable DirectQuery mode.
Config_EnableDirectQuery = true;

// ---------------------------------------------------------------------------
// Data source function
// ---------------------------------------------------------------------------

// The published function is the implementation re-typed, so the Get Data
// dialog renders a caption per parameter and an "Advanced options" section
// rather than asking for a bare record.
[DataSource.Kind = "StackableTrinoODBC", Publish = "StackableTrinoODBC.Publish"]
shared StackableTrinoODBC.Contents =
    Value.ReplaceType(StackableTrinoODBCImpl, StackableTrinoODBC.ContentsType);

StackableTrinoODBC.ContentsType = type function (
    server as (type text meta [
        Documentation.FieldCaption = "Server",
        Documentation.SampleValues = {"trino.example.com"}
    ]),
    port as (type number meta [
        Documentation.FieldCaption = "Port",
        Documentation.SampleValues = {8443}
    ]),
    catalog as (type text meta [
        Documentation.FieldCaption = "Catalog",
        Documentation.SampleValues = {"hive"}
    ]),
    optional schema as (type text meta [
        Documentation.FieldCaption = "Schema"
    ]),
    optional user as (type text meta [
        Documentation.FieldCaption = "User",
        Documentation.FieldDescription =
            "Ignored with a username and password. Leave empty with OAuth: the sign-in "
            & "supplies the identity, and a different name is refused as impersonation. "
            & "Required otherwise."
    ]),
    optional protocol as (type text meta [
        Documentation.FieldCaption = "Protocol",
        Documentation.AllowedValues = {"https", "http"}
    ]),
    optional options as (StackableTrinoODBC.OptionsType meta [
        Documentation.FieldCaption = "Advanced options"
    ]),
    // Only the OAuth 2.0 sign-in reads these two. DataSource.Path is what
    // carries them into StartLogin and Refresh, which receive the data source
    // path and nothing else; it also means a different issuer or client is a
    // different data source, with its own stored credential.
    optional oauthIssuer as (type text meta [
        Documentation.FieldCaption = "OAuth issuer URL",
        Documentation.FieldDescription =
            "Only for OAuth 2.0 sign-in: your identity provider's issuer URL, for example https://idp.example.com. Leave empty otherwise.",
        DataSource.Path = true
    ]),
    optional oauthClientId as (type text meta [
        Documentation.FieldCaption = "OAuth client ID",
        Documentation.FieldDescription =
            "Only for OAuth 2.0 sign-in: the client ID registered for Power BI at your identity provider. Leave empty otherwise.",
        DataSource.Path = true
    ])
) as table meta [
    Documentation.Name = "Stackable Trino"
];

// Keep in step with Config_AdvancedOptions. That list is what the connection
// string is built from and what the build checks against the driver's parser;
// this type is only what the dialog renders.
StackableTrinoODBC.OptionsType = type [
    optional Source = (type text meta [Documentation.FieldCaption = "Source"]),
    optional ClientTags = (type text meta [Documentation.FieldCaption = "Client tags"]),
    optional Path = (type text meta [Documentation.FieldCaption = "SQL path"]),
    optional TimeZone = (type text meta [
        Documentation.FieldCaption = "Time zone",
        Documentation.SampleValues = {"Europe/Berlin"}
    ]),
    optional Locale = (type text meta [Documentation.FieldCaption = "Locale"]),
    optional ClientInfo = (type text meta [Documentation.FieldCaption = "Client info"]),
    optional TraceToken = (type text meta [Documentation.FieldCaption = "Trace token"]),
    optional SessionUser = (type text meta [Documentation.FieldCaption = "Session user"]),
    // The role name is written bare. connect_params.rs renders Trino's own
    // `ROLE{name}` wire spelling itself, so a sample carrying it would be
    // double-wrapped into ROLE{ROLE{admin}}, and the braces would collide with
    // connection-string syntax besides. `ALL` and `NONE` are the two keywords.
    optional Roles = (type text meta [
        Documentation.FieldCaption = "Roles",
        Documentation.SampleValues = {"hive:admin"}
    ]),
    optional TlsVerify = (type text meta [
        Documentation.FieldCaption = "TLS verification",
        Documentation.AllowedValues = {"full", "ca", "none"}
    ]),
    optional Certificate = (type text meta [Documentation.FieldCaption = "CA certificate"]),
    optional ClientCertificate = (type text meta [
        Documentation.FieldCaption = "Client certificate"
    ]),
    // Bare, without the {braces} a hand-written connection string needs around
    // a `;`-separated value. This is the third convention for one format and
    // the reason is the same each time: braces are connection-string escaping,
    // and here the connection string is assembled from a record by
    // `Odbc.DataSource`, which escapes what it serialises. The same holds for
    // ResourceEstimates and ClientCapabilities below. README.md's "Values that
    // contain a semicolon" covers the two hand-written cases.
    optional SessionProperties = (type text meta [
        Documentation.FieldCaption = "Session properties",
        Documentation.SampleValues = {"query_max_run_time:10m;example.foo:bar"}
    ]),
    optional ResourceEstimates = (type text meta [
        Documentation.FieldCaption = "Resource estimates"
    ]),
    optional ClientCapabilities = (type text meta [
        Documentation.FieldCaption = "Client capabilities"
    ]),
    optional Encoding = (type text meta [
        Documentation.FieldCaption = "Spooling encoding",
        Documentation.AllowedValues = {"json", "json+zstd", "json+lz4"}
    ]),
    optional Proxy = (type text meta [Documentation.FieldCaption = "Proxy URL"]),
    optional ProxyUser = (type text meta [Documentation.FieldCaption = "Proxy user"]),
    optional QueryTimeout = (type number meta [
        Documentation.FieldCaption = "Query timeout (s)"
    ]),
    optional DisableCompression = (type logical meta [
        Documentation.FieldCaption = "Disable compression"
    ]),
    optional MaxAttempts = (type number meta [Documentation.FieldCaption = "Max attempts"])
];

StackableTrinoODBCImpl = (
    server as text,
    port as number,
    catalog as text,
    optional schema as text,
    optional user as text,
    optional protocol as text,
    optional options as record,
    // Read by the OAuth sign-in through the data source path, never passed to
    // the driver: the access token is all it needs.
    optional oauthIssuer as text,
    optional oauthClientId as text
) as table =>
    let
        // Matches the driver's own default. An unencrypted connection should
        // be something the user chose, not what they got by leaving the
        // optional protocol argument out; a plaintext coordinator takes
        // protocol = "http".
        effectiveProtocol = if protocol <> null then protocol else "https",

        ConnectionString = [
            Driver = Config_DriverName,
            Host = server,
            Port = Number.ToText(port),
            Catalog = catalog,
            Protocol = effectiveProtocol
        ],

        // Schema is optional in the connection string.
        ConnectionStringWithSchema =
            if schema <> null then
                ConnectionString & [Schema = schema]
            else
                ConnectionString,

        // An unrecognised option is an error rather than a value quietly
        // dropped: a misspelled key would otherwise change nothing, and a
        // report whose TimeZone silently did not apply still renders.
        suppliedOptions = if options <> null then options else [],
        unknownOptions =
            List.Difference(Record.FieldNames(suppliedOptions), Config_AdvancedOptions),
        checkedOptions =
            if List.Count(unknownOptions) > 0 then
                error "Unknown option: " & Text.Combine(unknownOptions, ", ")
            else
                suppliedOptions,

        // The dialog supplies every declared field, null for the ones left
        // blank, so a blank must be removed rather than stringified:
        // Text.From(null) is null, not "", and Odbc.DataSource refuses a
        // null-valued connection-string property with "The value for property
        // 'X' was of type Null, but we expected Number or Text".
        presentOptions = Record.SelectFields(
            checkedOptions,
            List.Select(
                Record.FieldNames(checkedOptions),
                each Record.Field(checkedOptions, _) <> null
            )
        ),

        // A connection string carries text. Numbers and logicals reach the
        // driver as "30" and "TRUE", both of which its parser accepts.
        optionsAsText = Record.FromList(
            List.Transform(
                Record.FieldValues(presentOptions),
                each if _ is text then _ else Text.From(_)
            ),
            Record.FieldNames(presentOptions)
        ),

        ConnectionStringWithOptions = ConnectionStringWithSchema & optionsAsText,

        // Credentials: PowerBI supplies username/password via the
        // credential system. Map them to the ODBC connection string.
        //
        // Under OAuth the access token from the sign-in goes to the driver as
        // AccessToken. The token names the identity, so no User is invented;
        // one the user typed into the dialog is still passed, and Trino judges
        // a disagreeing one as an impersonation request. Power BI calls Refresh
        // below once the access token has expired, and the next evaluation
        // connects with the new token; the driver never refreshes it itself.
        //
        // Under any other credential kind the `User` argument is passed
        // through, and an absent one is left absent rather than given a
        // stand-in name: a name the user did not choose would run their
        // queries as somebody else. Odbc.DataSource rejects the resulting
        // empty record with "The connection string is invalid. no properties
        // were defined", which is the failure for a missing User.
        Credential = Extension.CurrentCredential(),
        CredentialConnectionString =
            if Credential[AuthenticationKind]? = "UsernamePassword" then
                [User = Credential[Username], Password = Credential[Password]]
            else if Credential[AuthenticationKind]? = "OAuth" then
                [AccessToken = Credential[access_token]]
                    & (if user <> null then [User = user] else [])
            else if user <> null then
                [User = user]
            else
                [],

        // Build ODBC options with Trino-specific overrides.
        defaultConfig = BuildOdbcConfig(),

        SqlCapabilities = defaultConfig[SqlCapabilities] & [
            FractionalSecondsScale = 3,
            // GroupByCapabilities has no entry here, because it is not a
            // documented SqlCapabilities field. The GROUP BY relationship
            // belongs in the SQLGetInfo record instead, under SQL_GROUP_BY,
            // which the driver answers with SQL_GB_GROUP_BY_CONTAINS_SELECT.
            // That value is also the accurate one: Trino rejects a
            // non-aggregated select column absent from GROUP BY with
            // EXPRESSION_NOT_AGGREGATE, so it does not support GROUP BY
            // without restrictions.
            SupportsDerivedTable = true,
            SupportsTop = false
        ],

        // One entry is overridden, SQL_CONVERT_TIME, below. An override here
        // silently wins over SQLGetInfoW and cannot be corrected by fixing the
        // driver, so the record is otherwise reserved for what the driver gets
        // wrong, and this group it answers honestly: SQL_SQL92_PREDICATES, SQL_AGGREGATE_FUNCTIONS,
        // SQL_SQL92_RELATIONAL_JOIN_OPERATORS, SQL_SQL92_VALUE_EXPRESSIONS and
        // SQL_IDENTIFIER_QUOTE_CHAR.
        //
        // Two of them must never be overridden with a flat value. The driver
        // gates SQL_SQL92_PREDICATES and SQL_SQL92_RELATIONAL_JOIN_OPERATORS on
        // the coordinator's version, because MATCH and UNIQUE arrived in Trino
        // 482, OVERLAPS in 483 and CORRESPONDING in 475. A flat 0x3FFF or 0x3FF
        // asserts all of them on every server, and 0x3FF also claims NATURAL
        // JOIN, which a live 467 rejects with "NOT_SUPPORTED: Natural join not
        // supported", and UNION JOIN, which has no production in Trino's
        // grammar at any version. Folding any of those produces SQL the
        // coordinator refuses.
        //
        // Nothing Power Query generates is lost: comparison, IN,
        // LIKE, BETWEEN, IS NULL, EXISTS and the four join types are all in
        // the driver's ungated set.
        //
        // SQL_CONVERT_TIME is the driver's answer (every SQL_CVT_* bit) minus
        // SQL_CVT_TIMESTAMP, and that is a deliberate misreport: Trino can
        // cast TIME to TIMESTAMP. It anchors the time on the current date, as
        // ODBC's own conversion tables do ("SQL to C: Time", footnote [c]),
        // while Power BI folds a time slicer to
        // `cast(col as TIMESTAMP) = CAST('1899-12-30 hh:mm:ss' as TIMESTAMP)`,
        // anchoring on its own base date. That filter ran and silently matched
        // no row. Without the bit, Power BI refuses the fold and says so ("We
        // couldn't fold the expression to the data source"), which is the
        // honest outcome for a filter Trino cannot evaluate the way Power BI
        // means it. test_folding_contract.py pins the value to the driver's
        // answer and checks Trino's anchor is still the current date.
        SQLGetInfo = defaultConfig[SQLGetInfo] & [
            SQL_CONVERT_TIME = 0x01FDFFFF
        ],

        SQLColumns = (catalogName, schemaName, tableName, columnName, source) =>
            source,

        // The AstVisitor tells Power Query how to emit row limiting; without
        // it, folding fails even though LimitClauseKind.LimitOffset is set in
        // SqlCapabilities.
        //
        // Trino's grammar is `OFFSET count LIMIT count`, in that order.
        // `LIMIT 2 OFFSET 2` is rejected outright with "mismatched input
        // 'OFFSET'". Only a fold carrying both a skip and a take emits the
        // pair, so take-only folding never exposes the ordering.
        // `test_folding_contract.py` runs whatever this builds.
        AstVisitor = [
            LimitClause = (skip, take) =>
                let
                    offset = if skip <> null and skip > 0 then Text.Format("OFFSET #{0}", {skip}) else "",
                    separator = if offset <> "" and take <> null then " " else "",
                    limit = if take <> null then Text.Format("LIMIT #{0}", {take}) else ""
                in
                    [
                        Text = offset & separator & limit,
                        Location = "AfterQuerySpecification"
                    ],
            // Tell Power Query how to emit CAST expressions for typed
            // literals. Required for aggregation folding on non-SQL-Server
            // databases (from the PostgreSQL DirectQuery reference connector).
            //
            // Each record field is looked up by `typeInfo[TYPE_NAME]`, which is
            // this driver's own SQLGetTypeInfo output, so the field names are
            // Trino type names. A PostgreSQL name such as `TEXT`, `TIMESTAMPTZ`,
            // `TIMETZ`, `NUMERIC` or `FLOAT` matches nothing here and would fold
            // nothing. `test_folding_contract.py` asserts every field name
            // against SQLGetTypeInfo and every cast target against Trino.
            Constant =
                let
                    Quote = each Text.Format("'#{0}'", { _ }),
                    Cast = (value, typeName) => [
                        Text = Text.Format("CAST(#{0} as #{1})", { value, typeName })
                    ],
                    // An entry is added only where the cast is unambiguous. A
                    // wrong one is worse than an absent one: absent, Power
                    // Query evaluates the constant locally and the answer is
                    // still right, only unfolded. Microsoft documents this
                    // override as deprecated ("Providing an override for the
                    // Constant value within AstVisitor has been deprecated and
                    // may be removed in future implementations"), so the list
                    // is kept to what pays for itself.
                    //
                    // Three groups have no entry. Each is measured against a
                    // live Trino 483 coordinator:
                    //
                    //   CHAR      `CAST('abc' AS CHAR)` is char(1), so it
                    //             truncates to 'a' and does not equal
                    //             `CAST('abc' AS CHAR(3))`. An entry would fold
                    //             an equality filter into one matching no rows.
                    //             Trino cannot spell the width here, and
                    //             `varchar = char(n)` already compares true.
                    //   INTERVAL DAY TO SECOND, INTERVAL YEAR TO MONTH
                    //             Trino cannot cast varchar to either: "Cannot
                    //             cast varchar(10) to interval day to second".
                    //             There is no CAST target to name.
                    //   VARBINARY The constant is an M binary value, and
                    //             rendering it as Trino's `X'..'` literal
                    //             cannot be verified without Power BI Desktop.
                    //
                    // Power Query hands a text-valued constant to the visitor
                    // bare, not quoted: confirmed in Power BI Desktop on
                    // 2026-10-07, where `Cast(_, "VARCHAR")` folded a slicer
                    // into `CAST(hello world as VARCHAR)`. A text entry therefore
                    // quotes the value itself and doubles any single quote in
                    // it, or `O'Brien` ends the literal early.
                    //
                    // TODO: add UUID, JSON, TIME WITH TIME ZONE and TIMESTAMP
                    // WITH TIME ZONE, now that the quoting question above is
                    // settled. Each has a valid Trino cast.
                    Visitor = [
                        DECIMAL = each Cast(_, "DECIMAL"),
                        INTEGER = each Cast(_, "INTEGER"),
                        BIGINT = each Cast(_, "BIGINT"),
                        SMALLINT = each Cast(_, "SMALLINT"),
                        TINYINT = each Cast(_, "TINYINT"),
                        REAL = each Cast(_, "REAL"),
                        DOUBLE = each Cast(_, "DOUBLE PRECISION"),
                        BOOLEAN = each Cast(_, "BOOLEAN"),
                        DATE = each Cast(Quote(Date.ToText(_, "yyyy-MM-dd")), "DATE"),
                        VARCHAR = each Cast(Quote(Text.Replace(_, "'", "''")), "VARCHAR"),
                        // `fffffff`, not `sssssss`: in a custom format string
                        // `s` is the second and `f` is the fractional second,
                        // so the latter spelling renders the second eight times
                        // over instead of a fraction. Seven digits because an M
                        // datetime resolves to 100ns and Trino reads the width
                        // as the literal's precision; lower case so trailing
                        // zeros are kept and the width stays fixed, which `F`
                        // would not do. Trino coerces a wider literal to the
                        // column's own precision, so an equality filter on a
                        // `timestamp(3)` still matches.
                        TIMESTAMP = each Cast(Quote(DateTime.ToText(_, "yyyy-MM-dd HH:mm:ss.fffffff")), "TIMESTAMP"),
                        TIME = each Cast(Quote(Time.ToText(_, "HH:mm:ss.fffffff")), "TIME")
                    ]
                in
                    (typeInfo, ast) => Record.FieldOrDefault(Visitor, typeInfo[TYPE_NAME], each null)(ast[Value])
        ],

        // Pass through SQLGetTypeInfo from the driver unchanged.
        SQLGetTypeInfo = (types) => types,

        OdbcDatasource = Odbc.DataSource(
            ConnectionStringWithOptions,
            [
                HierarchicalNavigation = true,
                SoftNumbers = true,
                TolerateConcatOverflow = true,
                ClientConnectionPooling = true,
                CredentialConnectionString = CredentialConnectionString,
                SqlCapabilities = SqlCapabilities,
                SQLGetInfo = SQLGetInfo,
                SQLColumns = SQLColumns,
                SQLGetTypeInfo = SQLGetTypeInfo,
                AstVisitor = AstVisitor
            ]
        )
    in
        OdbcDatasource;

// ---------------------------------------------------------------------------
// Data source kind
// ---------------------------------------------------------------------------

StackableTrinoODBC = [
    TestConnection = (dataSourcePath) =>
        let
            json = Json.Document(dataSourcePath),
            server = json[server],
            port = json[port],
            catalog = json[catalog]
        in
            // Positional, in StackableTrinoODBC.ContentsType's order: the four
            // nulls are schema, user, protocol and options. Adding or moving a
            // parameter means updating this list; the test
            // connector_test_connection_passes_the_identity_provider_fields in
            // src/lib.rs fails until the two agree.
            {
                "StackableTrinoODBC.Contents",
                server,
                port,
                catalog,
                null,
                null,
                null,
                null,
                json[oauthIssuer]?,
                json[oauthClientId]?
            },
    // OAuth is last so the credential dialog does not open on the one kind
    // that needs the two identity-provider fields filled in.
    Authentication = [
        UsernamePassword = [],
        Implicit = [],
        OAuth = [
            StartLogin = StartLogin,
            FinishLogin = FinishLogin,
            Refresh = Refresh,
            Label = Extension.LoadString("OAuthLabel")
        ]
    ],
    Label = Extension.LoadString("DataSourceLabel")
];

// ---------------------------------------------------------------------------
// OAuth 2.0 sign-in: authorization code with PKCE
// ---------------------------------------------------------------------------
//
// Power BI shows the identity provider's sign-in page in its own window and
// stores the tokens and decides when to refresh them; the connector builds the
// sign-in URL and makes the token requests.
// That is what makes an interactive login possible at all: Power BI connects
// with SQL_DRIVER_NOPROMPT, under which the driver's own
// ExternalAuthentication flow is refused.
//
// The client is public and sends no secret. A .mez is a zip that anybody with
// the connector can open, so a secret in it would be public. PKCE (RFC 7636)
// binds the authorization code to a verifier that never leaves this machine
// until the token request, which is what stands in for the secret.

// The identity provider is whatever the connection dialog names: the issuer
// URL and the client ID registered there for Power BI. Both reach the sign-in
// through the data source path, and the endpoints are read from the issuer's
// OpenID Connect discovery document rather than built from the issuer, since
// identity providers lay them out differently.
OAuthRedirectUri = "https://oauth.powerbi.com/views/oauthredirect.html";

// The sign-in configuration for one data source path, or an error saying
// which part is missing or wrong. The issuer must be https (RFC 6749 sections
// 3.1 and 3.2), and the discovery document must name it as its issuer (OpenID
// Connect Discovery 1.0 section 4.3), so a document cannot send the sign-in
// to some other provider, and both endpoints it names must be https too.
// Surrounding spaces are dropped from both fields, so a value of spaces counts
// as empty, and trailing / from both issuers before they are compared,
// because discovery appends a path and providers differ on whether the issuer
// ends in one. A request that fails outright, an
// unreachable host or a certificate Windows does not trust, is reported the
// same way as a bad status, naming the discovery URL.
OAuthConfig = (dataSourcePath as text) as record =>
    let
        path = Json.Document(dataSourcePath),
        configuredIssuer = Text.Trim(path[oauthIssuer]?),
        clientId = Text.Trim(path[oauthClientId]?),
        incomplete =
            configuredIssuer = null or configuredIssuer = ""
                or clientId = null or clientId = "",
        issuer = Text.TrimEnd(configuredIssuer, "/"),
        url = issuer & "/.well-known/openid-configuration",
        response = Web.Contents(url, [
            ManualStatusHandling = {400, 401, 403, 404, 500, 502, 503}
        ]),
        status = try Value.Metadata(response)[Response.Status],
        parsed = try Json.Document(response),
        document = parsed[Value],
        discoveredIssuer = document[issuer]?,
        comparableIssuer =
            if discoveredIssuer is text then Text.TrimEnd(discoveredIssuer, "/") else null,
        // `and` short-circuits, so a value that is not text is refused rather
        // than raising inside Text.StartsWith.
        isHttps = (value) =>
            value is text and Text.StartsWith(value, "https://", Comparer.OrdinalIgnoreCase),
        shown = (value) => if value is text then value else "a value that is not text",
        fail = (message as text) => error Error.Record("Stackable Trino", message),
        unreadable = "Could not read the OpenID Connect discovery document at " & url & ": "
    in
        if incomplete then
            fail(
                "OAuth 2.0 sign-in needs both 'OAuth issuer URL' and 'OAuth client ID' "
                    & "in the connection dialog."
            )
        else if not Text.StartsWith(issuer, "https://", Comparer.OrdinalIgnoreCase) then
            fail("The OAuth issuer URL must start with https://: " & issuer)
        else if status[HasError] then
            fail(unreadable & status[Error][Message])
        else if status[Value] <> 200 then
            fail(unreadable & "HTTP " & Text.From(status[Value]))
        else if parsed[HasError] then
            fail(unreadable & parsed[Error][Message])
        else if not (document is record) then
            fail(unreadable & "not a JSON object")
        else if comparableIssuer <> issuer then
            fail(
                "The discovery document at " & url & " names the issuer "
                    & (
                        if discoveredIssuer is text then discoveredIssuer
                        else if discoveredIssuer = null then "none"
                        else "a value that is not text"
                    )
                    & ", not " & issuer & "."
            )
        else if document[authorization_endpoint]? = null then
            fail("The discovery document at " & url & " has no authorization_endpoint.")
        else if document[token_endpoint]? = null then
            fail("The discovery document at " & url & " has no token_endpoint.")
        else if not isHttps(document[authorization_endpoint]) then
            fail(
                "The discovery document at " & url & " gives an authorization_endpoint"
                    & " that does not use https: " & shown(document[authorization_endpoint])
            )
        else if not isHttps(document[token_endpoint]) then
            fail(
                "The discovery document at " & url & " gives a token_endpoint"
                    & " that does not use https: " & shown(document[token_endpoint])
            )
        else
            [
                ClientId = clientId,
                AuthorizationEndpoint = document[authorization_endpoint],
                TokenEndpoint = document[token_endpoint]
            ];

// offline_access is what makes the identity provider issue a refresh token.
// Without one Refresh has nothing to exchange, and every expired access token
// would mean signing in again.
OAuthScope = "openid offline_access";

OAuthWindowWidth = 720;
OAuthWindowHeight = 1024;

// Base64url without padding, as RFC 7636 section 4.2 requires of the
// challenge.
OAuthBase64Url = (bytes as binary) as text =>
    let
        base64 = Binary.ToText(bytes, BinaryEncoding.Base64),
        unpadded = Text.TrimEnd(base64, "="),
        urlSafe = Text.Replace(Text.Replace(unpadded, "+", "-"), "/", "_")
    in
        urlSafe;

// The verifier is two GUIDs: 72 characters, inside RFC 7636's 43 to 128, all
// of them from its unreserved set. Power BI hands Context back to FinishLogin
// unchanged, which is how the verifier, and the token endpoint and client
// read here, reach the token request. resourceUrl is the data source path.
StartLogin = (resourceUrl, state, display) =>
    let
        config = OAuthConfig(resourceUrl),
        verifier = Text.NewGuid() & Text.NewGuid(),
        challenge = OAuthBase64Url(
            Crypto.CreateHash(CryptoAlgorithm.SHA256, Text.ToBinary(verifier, TextEncoding.Ascii))
        ),
        query = [
            client_id = config[ClientId],
            response_type = "code",
            scope = OAuthScope,
            code_challenge_method = "S256",
            code_challenge = challenge,
            state = state,
            redirect_uri = OAuthRedirectUri
        ],
        // RFC 6749 section 3.1 lets the authorization endpoint carry a query
        // of its own, which must be kept when the sign-in parameters are added.
        separator = if Text.Contains(config[AuthorizationEndpoint], "?") then "&" else "?"
    in
        [
            LoginUri = config[AuthorizationEndpoint] & separator & Uri.BuildQueryString(query),
            CallbackUri = OAuthRedirectUri,
            WindowHeight = OAuthWindowHeight,
            WindowWidth = OAuthWindowWidth,
            Context = [
                Verifier = verifier,
                TokenEndpoint = config[TokenEndpoint],
                ClientId = config[ClientId]
            ]
        ];

// A refused sign-in arrives on the callback as ?error=..., not as a code.
FinishLogin = (context, callbackUri, state) =>
    let
        callback = Uri.Parts(callbackUri)[Query]
    in
        if callback[error]? <> null then
            OAuthError(callback)
        else
            OAuthTokenRequest(context[TokenEndpoint], [
                grant_type = "authorization_code",
                code = callback[code],
                code_verifier = context[Verifier],
                client_id = context[ClientId],
                redirect_uri = OAuthRedirectUri
            ]);

// Refresh gets no Context, so the configuration is read again from the data
// source path.
Refresh = (resourceUrl, refreshToken) =>
    let
        config = OAuthConfig(resourceUrl)
    in
        OAuthTokenRequest(config[TokenEndpoint], [
            grant_type = "refresh_token",
            refresh_token = refreshToken,
            client_id = config[ClientId]
        ]);

// The token endpoint answers a rejected request with a 4xx and a JSON body,
// so those statuses are handled here to reach the body rather than ending in
// a bare HTTP error. The record returned on success is the token response
// itself, which is what Power BI stores: access_token, refresh_token and
// expires_in.
OAuthTokenRequest = (tokenEndpoint as text, form as record) as record =>
    let
        response = Web.Contents(tokenEndpoint, [
            Content = Text.ToBinary(Uri.BuildQueryString(form)),
            Headers = [
                #"Content-Type" = "application/x-www-form-urlencoded",
                Accept = "application/json"
            ],
            ManualStatusHandling = {400, 401, 403}
        ]),
        body = Json.Document(response)
    in
        if body[error]? <> null then
            OAuthError(body)
        else
            body;

// RFC 6749 names the human-readable text error_description, which is what
// Keycloak sends; error alone is a code such as invalid_grant.
OAuthError = (failure as record) =>
    error Error.Record(
        failure[error],
        if failure[error_description]? <> null then
            failure[error_description]
        else
            failure[error]
    );

// ---------------------------------------------------------------------------
// Publishing metadata
// ---------------------------------------------------------------------------

StackableTrinoODBC.Publish = [
    Category = "Database",
    ButtonText = {Extension.LoadString("ButtonTitle"), Extension.LoadString("ButtonHelp")},
    LearnMoreUrl = "https://trino.io/",
    SupportsDirectQuery = Config_EnableDirectQuery,
    SourceImage = StackableTrinoODBC.Icons,
    SourceTypeImage = StackableTrinoODBC.Icons
];

StackableTrinoODBC.Icons = [
    Icon16 = {
        Extension.Contents("StackableTrinoODBC16.png"),
        Extension.Contents("StackableTrinoODBC20.png"),
        Extension.Contents("StackableTrinoODBC24.png"),
        Extension.Contents("StackableTrinoODBC32.png")
    },
    Icon32 = {
        Extension.Contents("StackableTrinoODBC32.png"),
        Extension.Contents("StackableTrinoODBC40.png"),
        Extension.Contents("StackableTrinoODBC48.png"),
        Extension.Contents("StackableTrinoODBC64.png")
    }
];

// ---------------------------------------------------------------------------
// ODBC configuration builder
// ---------------------------------------------------------------------------

BuildOdbcConfig = () as record =>
    let
        Merge = (previous as record, optional caps as record, optional funcs as record, optional getInfo as record) as record =>
            let
                newCaps = if (caps <> null) then previous[SqlCapabilities] & caps else previous[SqlCapabilities],
                newFuncs = if (funcs <> null) then previous[SQLGetFunctions] & funcs else previous[SQLGetFunctions],
                newGetInfo = if (getInfo <> null) then previous[SQLGetInfo] & getInfo else previous[SQLGetInfo]
            in
                [SqlCapabilities = newCaps, SQLGetFunctions = newFuncs, SQLGetInfo = newGetInfo],

        defaultConfig = [
            SqlCapabilities = [],
            SQLGetFunctions = [],
            SQLGetInfo = []
        ],

        // Parameter bindings disabled, so inline literals instead.
        withParams =
            if (Config_UseParameterBindings = false) then
                let
                    caps = [
                        SupportsNumericLiterals = true,
                        SupportsStringLiterals = true,
                        SupportsOdbcDateLiterals = true,
                        SupportsOdbcTimeLiterals = true,
                        SupportsOdbcTimestampLiterals = true
                    ],
                    funcs = [
                        SQL_API_SQLBINDPARAMETER = false
                    ]
                in
                    Merge(defaultConfig, caps, funcs)
            else
                defaultConfig,

        // String literal escaping.
        withEscape =
            if (Config_StringLiteralEscapeCharacters <> null) then
                Merge(withParams, [StringLiteralEscapeCharacters = Config_StringLiteralEscapeCharacters])
            else
                withParams,

        // LIMIT/OFFSET clause style.
        withLimitClauseKind =
            Merge(withEscape, [LimitClauseKind = Config_LimitClauseKind]),

        // CAST instead of CONVERT.
        //
        // Kept even though the driver already reports SQL_FN_CVT_CAST and no
        // CONVERT, because the M engine's documented default is to attempt
        // CONVERT and this is the documented way to redirect it. The override
        // agrees with the driver rather than contradicting it.
        withCastOrConvert =
            if (Config_UseCastInsteadOfConvert <> null) then
                let
                    value =
                        if (Config_UseCastInsteadOfConvert = true) then
                            ODBC[SQL_FN_CVT][SQL_FN_CVT_CAST]
                        else
                            ODBC[SQL_FN_CVT][SQL_FN_CVT_CONVERT],
                    getInfo = [SQL_CONVERT_FUNCTIONS = value]
                in
                    Merge(withLimitClauseKind, null, null, getInfo)
            else
                withLimitClauseKind,

        // SQL conformance override.
        withSqlConformance =
            if (Config_SqlConformance <> null) then
                Merge(withCastOrConvert, null, null, [SQL_SQL_CONFORMANCE = Config_SqlConformance])
            else
                withCastOrConvert
    in
        withSqlConformance;

// ---------------------------------------------------------------------------
// Helper modules (loaded from .pqm files bundled in the .mez)
// ---------------------------------------------------------------------------

Extension.LoadFunction = (name as text) =>
    let
        binary = Extension.Contents(name),
        asText = Text.FromBinary(binary)
    in
        Expression.Evaluate(asText, #shared);

ODBC = Extension.LoadFunction("OdbcConstants.pqm");
