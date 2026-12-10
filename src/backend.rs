//! Core type definitions for the Trino backend ([`TrinoBackend`],
//! [`TrinoConnection`], [`TrinoStatement`]) plus `connect`, `disconnect`,
//! `end_tran`, error mapping, and the thin [`Backend`] delegation layer.
//! Statement execution, catalog metadata, `SQLGetInfo`, and parameter binding
//! live in the submodules.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use snafu::Snafu;
use stackable_odbc_core::types::QueryTimeout;

use crate::type_conversion::SessionZone;
use stackable_odbc_core::{
    backend::Backend,
    errors::OdbcError,
    prompt::Prompter,
    setup::{ConfigRequest, SetupError},
    types::{
        ColumnDescriptor, ColumnPrivilegeRow, ColumnPrivilegesQuery, ColumnRow, ColumnValue,
        ColumnsQuery, ConnectParams, CursorBehavior, ExecuteOutcome, ForeignKeyRow,
        ForeignKeysQuery, InfoValue, ParamDescriptor, PrimaryKeyRow, PrimaryKeysQuery,
        ProcedureColumnRow, ProcedureColumnsQuery, ProcedureRow, ProceduresQuery, SQL_CB_NULL,
        SQL_CN_ANY, SQL_FN_CVT_CAST, SQL_FN_TSI_DAY, SQL_FN_TSI_HOUR, SQL_FN_TSI_MINUTE,
        SQL_FN_TSI_MONTH, SQL_FN_TSI_QUARTER, SQL_FN_TSI_SECOND, SQL_FN_TSI_WEEK, SQL_FN_TSI_YEAR,
        SQL_GB_GROUP_BY_CONTAINS_SELECT, SQL_IC_LOWER, SQL_NC_END, SQL_NNC_NON_NULL,
        SQL_SQ_COMPARISON, SQL_SQ_CORRELATED_SUBQUERIES, SQL_SQ_EXISTS, SQL_SQ_IN,
        SQL_SQ_QUANTIFIED, SQL_TC_DML, SQL_TXN_READ_UNCOMMITTED, SQL_U_UNION, SQL_U_UNION_ALL,
        SpecialColumnRow, SpecialColumnsQuery, SqlState, StatisticsQuery, StatisticsRow,
        TablePrivilegeRow, TablePrivilegesQuery, TableRow, TablesQuery, TypeInfoRow, ValueWarning,
        format_odbc_version, parse_dotted_version,
    },
};
use trino_rust_client::{
    Client, ClientBuilder, TlsVerification, Trino,
    auth::{Auth, OAuth2Config},
    proxy::Proxy,
    ssl::Ssl,
};

use crate::backend::prompt::{BrowserPrompter, ClientRedirect};

mod describe_param;
mod execute;
mod prompt;
mod setup;

/// The request timeout used for `SQL_ATTR_CONNECTION_TIMEOUT = 0`, the spec's
/// "there is no timeout".
///
/// `ClientBuilder::client_request_timeout` takes a `Duration` and reaches
/// `reqwest::ClientBuilder::timeout`, neither of which can express "none", so
/// the value has to stand in for it. `u32::MAX` seconds is roughly 136 years:
/// long enough that no application can tell it from waiting forever, and small
/// enough that adding it to an `Instant` cannot overflow.
const NO_TIMEOUT: Duration = Duration::from_secs(u32::MAX as u64);

/// The per-request timeout to build the HTTP client with.
///
/// `SQL_ATTR_CONNECTION_TIMEOUT` bounds "any request on the connection", which
/// is exactly what the client's per-request timeout is, so it wins over the
/// `QueryTimeout` connection-string key when the application set one: an
/// attribute set through the API is the more specific instruction, and the key
/// stays the default for everything that sets nothing.
///
/// `Some(0)` is the spec's "there is no timeout" and must not be read as
/// unset, which would reimpose a 30-second cap on an application that
/// explicitly asked for none. See [`NO_TIMEOUT`] for why it is a duration
/// rather than an absence.
fn request_timeout(connection_timeout: Option<u32>, from_connection_string: Duration) -> Duration {
    match connection_timeout {
        Some(0) => NO_TIMEOUT,
        Some(secs) => Duration::from_secs(u64::from(secs)),
        // The key sets the same thing as the attribute, so its `0` means the
        // same thing. Passed through as a zero `Duration` it reaches reqwest as
        // a request that expires before it is sent, failing every query on the
        // connection, which is not what an operator writing `QueryTimeout=0`
        // can have meant.
        None if from_connection_string.is_zero() => NO_TIMEOUT,
        None => from_connection_string,
    }
}

/// The deadline to bound the login round trip with, if any.
///
/// `Some(0)` is the spec's "the timeout is disabled and a connection attempt
/// will wait indefinitely", which is what no deadline already does, so it
/// collapses onto the unset case.
fn login_deadline(login_timeout: Option<u32>) -> Option<Duration> {
    match login_timeout {
        Some(0) | None => None,
        Some(secs) => Some(Duration::from_secs(u64::from(secs))),
    }
}

/// The name to report as `SQL_USER_NAME`, which the spec defines as "the name
/// used in a particular database, which can be different from the login name".
///
/// The two differ here. Under `ExternalAuthentication`, or with an access token
/// and no `User`, there is no `User` at all, since `connect` calls
/// `ClientBuilder::without_user`, and the coordinator derives the identity from
/// the login or the token: the connection string names
/// nobody while the session runs as somebody. So `probed`, Trino's own
/// `current_user` as read by [`probe_session`], wins whenever it is available,
/// for the reason [`TrinoBackend::current_catalog`] reads the session.
///
/// Only a failed probe reaches the fallbacks, ordered by how close each is to
/// the question. `SessionUser` comes first: a connection that carried one and
/// still succeeded is one whose impersonation Trino permitted, so the session
/// runs as that name, while `User` merely authenticated. The empty string is
/// the spec's "not available" for a string info type, reachable only when a
/// failed probe meets an `ExternalAuthentication` connection that named no
/// user.
///
/// `SessionUser` cannot be demonstrated against the test stack: its default
/// access control refuses the connect with `Access Denied: User admin cannot
/// impersonate user analyst`, the same rule
/// `integration-tests/suites/test_oauth.py` measures for a disagreeing `User`.
fn session_user_name(
    probed: Option<&str>,
    session_user: Option<&str>,
    user: Option<&str>,
) -> String {
    probed
        .or(session_user)
        .or(user)
        .unwrap_or_default()
        .to_string()
}

/// Trino's session property for a `SET TIME ZONE`, which the coordinator
/// returns as `X-Trino-Set-Session` and clears again on `SET TIME ZONE LOCAL`
/// (`SetTimeZoneTask.java`, `SystemSessionProperties.TIME_ZONE_ID`).
const TIME_ZONE_ID_PROPERTY: &str = "time_zone_id";

/// The session time zone a statement's timestamp-with-time-zone values are
/// delivered in.
///
/// In the order Trino itself applies them: a `SET TIME ZONE` in force
/// (`time_zone_id`), else `TimeZone=` (sent as `X-Trino-Time-Zone`), else the
/// coordinator's default, read at connect. A `time_zone_id` this driver cannot
/// read falls through rather than failing the fetch.
fn effective_session_zone(
    time_zone_id: Option<&str>,
    configured: Option<SessionZone>,
    server_default: SessionZone,
) -> SessionZone {
    let set = time_zone_id.and_then(|id| {
        let zone = SessionZone::parse(id);
        if zone.is_none() {
            tracing::warn!(
                time_zone_id = id,
                "unrecognised session time zone; ignoring it"
            );
        }
        zone
    });
    set.or(configured).unwrap_or(server_default)
}
// `pub(crate)` only under `cfg(test)`: the FFI integration tests
// (`ffi_integration_tests.rs`, a sibling of this module under `lib.rs`) need to
// reach the `TRINO_*` capability bitmap constants declared in `info`. Non-test
// callers of this module are descendants of `backend` and can already see a
// plain private `mod info`.
#[cfg(test)]
pub(crate) mod info;
#[cfg(not(test))]
mod info;
mod metadata;
mod params;
pub(crate) mod types;

/// The interval units Trino's `date_add` / `date_diff` accept, reported for
/// both `SQL_TIMEDATE_ADD_INTERVALS` and `SQL_TIMEDATE_DIFF_INTERVALS`.
///
/// Kept in step with `crate::escape_dialect::trino_interval_unit`, which is
/// what turns each of these into the quoted unit Trino wants;
/// `advertised_intervals_are_all_rewritable` asserts the two agree.
pub(crate) const TRINO_TIMESTAMP_INTERVALS: u32 = SQL_FN_TSI_SECOND
    | SQL_FN_TSI_MINUTE
    | SQL_FN_TSI_HOUR
    | SQL_FN_TSI_DAY
    | SQL_FN_TSI_WEEK
    | SQL_FN_TSI_MONTH
    | SQL_FN_TSI_QUARTER
    | SQL_FN_TSI_YEAR;

/// SQLSTATE for "operation canceled", which core provides no named
/// constructor for. See [`TrinoError::OperationCancelled`].
const SQL_STATE_CANCELLED: &str = "HY008";

/// Trino's `USER_CANCELED` error code, reported when a query is killed while a
/// request against it is in flight.
///
/// From Trino's `StandardErrorCode` enum, where it sits in the `USER_ERROR`
/// range alongside `PERMISSION_DENIED` (4), which the arm below it names.
const TRINO_ERROR_USER_CANCELED: i32 = 3;

/// The cause attached to a [`TrinoError::Query`] or
/// [`TrinoError::OperationCancelled`].
///
/// Two shapes, because the two kinds of failure carry very different amounts
/// of text. A transport error's own `Display` is a single line and is kept
/// whole. A server-side `QueryError` renders the coordinator's entire
/// `failure_info`, its Java stack, and core walks the whole causal chain into
/// the `SQLGetDiagRec` message, so keeping it whole put between 1,700 and
/// 15,000 characters into every diagnostic (measured against a live
/// coordinator; `DIVISION_BY_ZERO` was the worst at ~30 KB of UTF-16 across
/// ~168 frames).
///
/// None of that is actionable through ODBC: the stack describes the
/// coordinator's internals, the application already gets Trino's own error code
/// verbatim through `NativeErrorPtr`, and the summary naming the failure is the
/// first line. The stack is therefore logged at `debug` rather than marshalled:
/// `ODBC_LOG_LEVEL` and `ODBC_LOG_FILE` are what a person debugging Trino
/// itself reaches for.
#[derive(Debug, Snafu)]
pub enum QueryCause {
    /// A transport failure, kept verbatim; its `Display` is already one line.
    #[snafu(display("{source}"))]
    Transport {
        source: trino_rust_client::error::Error,
    },
    /// A server-side rejection, reduced to what an application can act on.
    #[snafu(display("query error [{error_name}]: {message}"))]
    Server { error_name: String, message: String },
}

/// Split a client error into the native error code and the cause to attach.
///
/// The single place `failure_info` is dropped, so the decision is made once for
/// every arm that carries a cause.
fn query_cause(e: trino_rust_client::error::Error) -> (QueryCause, i32) {
    use trino_rust_client::error::Error;
    match e {
        Error::Query(query_error) => {
            // Logged rather than discarded: this is the only copy, and it is
            // what a person debugging the coordinator wants.
            if let Some(ref failure) = query_error.failure_info {
                tracing::debug!(
                    error_name = %query_error.error_name,
                    failure_info = ?failure,
                    "Trino failure_info; omitted from the SQLGetDiagRec message, \
                     which carries the summary and the native error code"
                );
            }
            let native_error = query_error.error_code;
            (
                QueryCause::Server {
                    error_name: query_error.error_name,
                    message: query_error.message,
                },
                native_error,
            )
        }
        // A transport failure has no Trino error code, and `0` is the spec's
        // "no native code".
        other => (QueryCause::Transport { source: other }, 0),
    }
}

/// Whether this connection's link to the coordinator is still believed usable.
///
/// Backs [`Backend::connection_dead`], which a connection pool reads on every
/// checkout. The spec's own note on that attribute is that "a driver can
/// improve performance by minimizing the number of times that information is
/// sent or requested from the server", so this is a flag the error path sets
/// rather than a probe: no round trip happens when it is read.
///
/// Shared by `Arc` between the [`TrinoConnection`], every [`TrinoStatement`]
/// it produced and its [`TrinoCancelToken`]s. Each of those issues its own HTTP
/// requests, and a link failure observed on any of them is a fact about the
/// connection they all share: a `SQLFetch` that cannot reach the coordinator
/// is the most likely place to learn it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Liveness(Arc<AtomicBool>);

impl Liveness {
    /// Mark the link dead if `error` is a connection-level failure.
    ///
    /// Only [`TrinoError::CommunicationLinkFailure`] counts, which
    /// [`map_trino_error`] produces for a reqwest error whose `is_connect()` is
    /// set. A timeout, an auth rejection and a server-side query failure all
    /// leave the link intact, and `SQL_CD_TRUE` asserts the connection *has
    /// been lost* rather than merely that something went wrong. The asymmetry
    /// core documents applies: `false` means "not known to be dead", so
    /// under-reporting here is the safe direction.
    fn note(&self, error: &TrinoError) {
        if matches!(error, TrinoError::CommunicationLinkFailure { .. }) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn is_dead(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// [`map_trino_error`], recording a connection-level failure on the way past.
///
/// This is not a second place that decides the SQLSTATE: it delegates the
/// whole classification and only observes the result, so the rule that every
/// client error is classified in exactly one place still holds. Use it wherever
/// a [`Liveness`] handle is in scope; the bare [`map_trino_error`] remains
/// correct where none is.
pub(crate) fn map_trino_error_on(
    liveness: &Liveness,
    e: trino_rust_client::error::Error,
) -> TrinoError {
    let mapped = map_trino_error(e);
    liveness.note(&mapped);
    mapped
}

/// The error a statement reports for a cancellation it learned about from the
/// token, with no failed request to classify.
///
/// This is the between-requests half of the pair
/// [`TrinoError::OperationCancelled`] documents; the in-flight half comes from
/// [`map_trino_error`]. Both reach the application as `HY008`, and core
/// relabels either to `HYT00` when the failure follows a query timeout it
/// armed.
///
/// Reporting Trino's own `USER_CANCELED` name and code 3 here is a statement of
/// fact: `cancel` publishes the flag alongside a `DELETE` it also reports on,
/// so the coordinator has been told to stop.
pub(crate) fn cancelled_between_requests() -> TrinoError {
    TrinoError::OperationCancelled {
        source: QueryCause::Server {
            error_name: "USER_CANCELED".to_owned(),
            message: "the query was cancelled".to_owned(),
        },
        native_error: TRINO_ERROR_USER_CANCELED,
    }
}

/// An error's own text followed by every cause beneath it, joined with `: `.
///
/// [`TrinoError::CommunicationLinkFailure`] carries a `String` rather than a
/// source, so whatever is not flattened here is lost: core's `Diagnostics`
/// walks a cause chain, but only one still attached to the error it is handed.
///
/// Worth flattening because `reqwest::Error` names only its own layer. A
/// refused port, a certificate signed by an authority the client does not
/// trust, and a host that does not resolve all display as `error sending
/// request for url (...)`, and the sentence separating them sits one or more
/// `source()` calls further down. Without it an application holding only the
/// diagnostic record cannot tell a TLS rejection from a coordinator that is
/// switched off.
///
/// A cause whose text the message already carries is skipped, because the
/// layers quote each other and a repeated segment lengthens the record without
/// adding to it.
fn flatten_causes(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut cause = err.source();
    while let Some(e) = cause {
        let segment = e.to_string();
        if !text.contains(&segment) {
            text.push_str(": ");
            text.push_str(&segment);
        }
        cause = e.source();
    }
    text
}

/// Classify a `trino_rust_client` error into the [`TrinoError`] variant whose
/// SQLSTATE the failure deserves: `08S01` for a lost link, `HYT00` for a
/// timeout, `28000` for an authentication rejection, `HY008` for a cancelled
/// query, `HY000` for everything else.
///
/// **Every** error from the client library goes through here. Hand-building a
/// `TrinoError` at the call site degrades a specific SQLSTATE to `HY000` and
/// throws away Trino's own error code, which `SQLGetDiagRec` reports through
/// `NativeErrorPtr` and is the only value an application can act on.
///
/// Prefer [`map_trino_error_on`] wherever a [`Liveness`] handle is in scope: it
/// delegates the whole classification here and only observes the result, which
/// is what carries a connection-level failure to
/// `SQL_ATTR_CONNECTION_DEAD`.
pub(crate) fn map_trino_error(e: trino_rust_client::error::Error) -> TrinoError {
    use trino_rust_client::error::Error;
    match e {
        // Checked before the catch-all `Error::Query` arm at the bottom, which
        // would otherwise swallow this into `TrinoError::Query` and report
        // HY000 for a cancellation the spec gives its own SQLSTATE.
        Error::Query(ref query_error) if query_error.error_code == TRINO_ERROR_USER_CANCELED => {
            let (source, native_error) = query_cause(e);
            TrinoError::OperationCancelled {
                source,
                native_error,
            }
        }
        Error::HttpError(ref req_err) if req_err.is_connect() => {
            TrinoError::CommunicationLinkFailure {
                message: format!("unable to reach Trino server: {}", flatten_causes(req_err)),
            }
        }
        Error::HttpError(ref req_err) if req_err.is_timeout() => TrinoError::QueryTimeout {
            message: format!("request timed out: {}", flatten_causes(req_err)),
        },
        Error::HttpNotOk(ref status, ref reason)
            if status.as_u16() == 401 || status.as_u16() == 403 =>
        {
            TrinoError::AuthFailure {
                message: format!("HTTP {status}: {reason}"),
            }
        }
        Error::Forbidden { ref message } => TrinoError::AuthFailure {
            message: message.clone(),
        },
        // A login that was refused by the identity provider, or one nobody
        // completed inside `ExternalAuthenticationTimeout`. Both arrive as
        // `Error::OAuth2`, and both are authentication failures rather than
        // query failures. `validate_connection` keeps `AuthFailure` at its own
        // SQLSTATE instead of reclassifying it to `08001`, which is what makes
        // the code reach an application that failed during connect.
        Error::OAuth2(ref message) => TrinoError::AuthFailure {
            message: format!("OAuth2 authentication failed: {message}"),
        },
        Error::ReachMaxAttempt(n) => TrinoError::QueryTimeout {
            message: format!("query failed after {n} retry attempts"),
        },
        // The client's own transaction-state errors: a nesting attempt, an end
        // with nothing open, or a `START TRANSACTION` whose id never came back
        // in `X-Trino-Started-Transaction-Id`. None is a server-side rejection,
        // so none carries a Trino error code, and the catch-all below would
        // present a driver-side protocol failure as a failed query with a
        // native code of `0`.
        //
        // `HY000` by way of `TrinoError::General`, which is what the spec asks
        // for: "an error occurred for which there was no specific SQLSTATE".
        // ODBC's transaction-state codes are `25S01`, `25S02` and `25S03`, and
        // all three belong to `SQLEndTran`'s table for *global* transaction
        // outcomes, not to the statement functions this surfaces through.
        Error::Transaction(ref message) => TrinoError::General {
            message: format!("transaction error: {message}"),
        },
        // Everything else, which is where a server-side `Error::Query` lands.
        // Its `QueryError` is the only shape carrying Trino's own error code;
        // a transport failure has none, and `0` is the spec's "no native
        // code".
        //
        // PERMISSION_DENIED (code 4) never reaches here: the client's
        // `From<QueryError> for Error` turns it into `Error::Forbidden` and
        // drops the code on the way, so that one maps to 28000 above with a
        // native code of 0.
        other => {
            let (source, native_error) = query_cause(other);
            TrinoError::Query {
                source,
                native_error,
            }
        }
    }
}

/// Log Trino server-side stats from a `QueryResult` page.
///
/// These stats come directly from the Trino coordinator and are the authoritative
/// measure of server-side execution time, separating it from HTTP/client overhead.
pub(crate) fn log_page_stats(stats: &trino_rust_client::Stat, page_number: u32) {
    tracing::info!(
        page = page_number,
        trino_elapsed_ms = stats.elapsed_time_millis,
        trino_cpu_ms = stats.cpu_time_millis,
        trino_wall_ms = stats.wall_time_millis,
        trino_queued_ms = stats.queued_time_millis,
        trino_rows = stats.processed_rows,
        trino_bytes = stats.processed_bytes,
        trino_peak_mem = stats.peak_memory_bytes,
        trino_state = %stats.state,
        "trino server stats"
    );
}

/// Execute a SQL query and collect all rows.
///
/// Delegates to `client.get_all()`, which paginates internally using
/// `get_retry()`/`get_next_retry()` (exponential backoff) and preserves column
/// metadata for zero-row results. Trino error code 4 (PERMISSION_DENIED) is
/// converted to `Error::Forbidden` by the client's `From<QueryError>` impl, so
/// [`map_trino_error`] yields SQLSTATE 28000; other query failures arrive as
/// `Error::Query` and map to the general variant.
///
/// Note: `get_all()` exposes no per-page stats, so [`log_page_stats`] is not
/// called here. The main query path in `execute.rs` still logs per-page stats.
pub(crate) fn query_all_rows(
    conn: &TrinoConnection,
    sql: String,
) -> Result<Vec<trino_rust_client::Row>, TrinoError> {
    query_all_rows_within(conn, sql, None)
}

/// [`query_all_rows`], optionally abandoned after `deadline`.
///
/// The deadline is imposed inside the runtime rather than on the HTTP client,
/// because the client's own request timeout is a per-request bound configured
/// once at connect and shared by every later query. This one bounds the whole
/// call, paging included, which is what `SQL_ATTR_LOGIN_TIMEOUT` asks for
/// and what a per-request timeout cannot express.
///
/// Expiry is `HYT00`, via [`TrinoError::QueryTimeout`]: the spec tells a driver
/// to "return SQLSTATE HYT00 (Timeout expired) anytime that it is possible to
/// time out in a situation not associated with query execution or login", and
/// `SQLDriverConnect`'s own diagnostics table lists `HYT00` for the login case
/// as well. `validate_connection` passes that variant through unreclassified
/// for exactly this reason.
fn query_all_rows_within(
    conn: &TrinoConnection,
    sql: String,
    deadline: Option<Duration>,
) -> Result<Vec<trino_rust_client::Row>, TrinoError> {
    let _span = tracing::info_span!("trino.query_all_rows").entered();

    let query = conn.client.get_all::<trino_rust_client::Row>(sql);
    let result = match deadline {
        Some(d) => conn
            .runtime
            .block_on(async { tokio::time::timeout(d, query).await })
            .map_err(|_| TrinoError::QueryTimeout {
                message: format!("timed out after {} seconds", d.as_secs()),
            })?,
        None => conn.runtime.block_on(query),
    };

    let rows = result
        // `statement_error`, not `map_trino_error_on`: this runs the catalog
        // functions and `validate_connection`, and a statement failing inside
        // an open transaction aborts the whole transaction whichever path
        // submitted it.
        .map_err(|e| conn.statement_error(e))?
        .into_vec();

    tracing::info!(total_rows = rows.len(), "query_all_rows complete");

    Ok(rows)
}

/// Build the statement used to prove the connection works.
///
/// With no catalog configured this is `SELECT 1`, which Trino answers without
/// touching a connector while still running the full authentication path.
///
/// When a catalog *is* configured the probe must also prove that the catalog
/// exists, and `SELECT 1` does not: Trino never resolves the session catalog
/// for a query that does not reference one, so a nonexistent catalog would
/// connect happily and only fail at the application's first real query.
///
/// `LIKE ''` is what keeps this bounded. Catalog resolution happens before the
/// pattern is applied, so an unknown catalog still fails with
/// `CATALOG_NOT_FOUND`, but no schema is named `''`, so the probe returns zero
/// rows instead of every schema in the catalog, which may be thousands.
fn validation_query(catalog: Option<&str>) -> String {
    match catalog {
        // Delimited identifier: a `"` inside the name is escaped by doubling.
        Some(cat) => format!("SHOW SCHEMAS FROM \"{}\" LIKE ''", cat.replace('"', "\"\"")),
        None => "SELECT 1".to_string(),
    }
}

/// Prove that the freshly built client can reach and use Trino.
///
/// `ClientBuilder::build` performs no I/O. Without this round trip
/// `SQLDriverConnect` would report success against an unreachable coordinator,
/// wrong credentials or a catalog that does not exist, and the failure would
/// surface on the application's first query, long after the spec and every
/// application expect a connection error.
///
/// Failures are reclassified for the connect-time context: a transport failure
/// becomes `08001`, the SQLSTATE for establishing a connection, where
/// [`map_trino_error`] produces `08S01` for the same error mid-session. A
/// connection whose catalog does not resolve can run nothing, so it counts as a
/// failure to establish too. Two variants are already right for connect time
/// and pass through unchanged: `AuthFailure` keeps `28000` and `QueryTimeout`
/// keeps `HYT00`, both more specific than `08001`.
///
/// `login_timeout` is `SQL_ATTR_LOGIN_TIMEOUT`, the seconds "to wait for a
/// login request to complete before returning to the application", and this
/// call is that login. It is applied here and not on the HTTP client, whose
/// request timeout also bounds every later query; the two attributes are set
/// separately. `Some(0)` never arrives: [`login_deadline`] collapses the spec's
/// "wait indefinitely" onto the unset case.
fn validate_connection(
    conn: &TrinoConnection,
    catalog: Option<&str>,
    login_timeout: Option<Duration>,
) -> Result<(), TrinoError> {
    let _span = tracing::info_span!("trino.validate_connection").entered();

    match query_all_rows_within(conn, validation_query(catalog), login_timeout) {
        Ok(_) => {
            tracing::debug!("connection validated");
            Ok(())
        }
        // Already correct for connect time, and more specific than 08001.
        Err(e @ (TrinoError::AuthFailure { .. } | TrinoError::QueryTimeout { .. })) => Err(e),
        Err(e) => Err(connection_failed(e)),
    }
}

/// Restate a validation failure as 08001, the SQLSTATE the spec reserves for
/// the connection functions, keeping what caused it.
///
/// Trino's error code is lifted out of the restated error because
/// `SQLGetDiagRec` reads the native error from the diagnostic record rather
/// than from the causal chain, so a code left inside the source would not
/// reach the application.
fn connection_failed(e: TrinoError) -> TrinoError {
    let native_error = match &e {
        TrinoError::Query { native_error, .. } => *native_error,
        _ => 0,
    };
    TrinoError::ConnectionFailed {
        source: Box::new(e),
        native_error,
    }
}

/// Ask the coordinator the two facts about itself the driver cannot derive,
/// for `SQL_DBMS_VER` and `SQL_USER_NAME`.
///
/// One round trip for both. They are asked together because the alternative is
/// a second one on every connect, and a BI tool opens connections far more
/// often than it reads either value.
///
/// Any failure degrades rather than propagates. A driver must not refuse a
/// connection because it could not learn the server version: the connection
/// is already proven usable by [`validate_connection`] before this runs, and
/// `""` is the spec's own "not available" for both info types. The user has a
/// further fallback in [`session_user_name`], which the caller applies.
///
/// Trino's `version()` returns a bare integer for modern releases (`"467"`)
/// and a dotted string for pre-0.216 releases (`"0.215"`); development builds
/// append a suffix (`"468-SNAPSHOT"`). [`parse_dotted_version`] handles all
/// three. An unparseable version does not discard the user, which is why the
/// two are read into the result independently rather than through a shared
/// early return.
fn probe_session(conn: &TrinoConnection) -> SessionProbe {
    let rows = match query_all_rows(
        conn,
        "SELECT version(), current_user, current_timezone()".to_string(),
    ) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "could not read the Trino server version and session user");
            return SessionProbe::default();
        }
    };

    let values = rows.first().map(|row| row.value()).unwrap_or_default();
    let column = |index: usize| values.get(index).and_then(|v| v.as_str());

    let mut probe = SessionProbe {
        user: column(1).map(str::to_string),
        time_zone: column(2).and_then(SessionZone::parse),
        ..SessionProbe::default()
    };
    if probe.user.is_none() {
        tracing::warn!("SELECT current_user returned no usable value");
    }
    if probe.time_zone.is_none() {
        // Falls back to UTC, which shifts every timestamp-with-time-zone value
        // by the server's offset, so it must not pass silently.
        tracing::warn!(
            current_timezone = column(2),
            "SELECT current_timezone() returned no zone this driver can read; \
             delivering time-zone values in UTC unless TimeZone= is set"
        );
    }

    let Some(raw) = column(0) else {
        tracing::warn!("SELECT version() returned no usable value");
        return probe;
    };

    match parse_dotted_version(raw) {
        Some((major, minor, release)) => {
            let formatted = format_odbc_version(major, minor, release);
            tracing::debug!(
                raw,
                formatted,
                major,
                user = probe.user,
                "Trino session probe"
            );
            // The spec permits appending the data source's own version string
            // after the ##.##.#### prefix.
            probe.dbms_version = format!("{formatted} ({raw})");
            probe.server_major = major;
        }
        None => tracing::warn!(raw, "could not parse the Trino server version"),
    }
    probe
}

/// What [`probe_session`] learned from the coordinator.
///
/// The default, an empty string with major `0` and no user, is the "probe failed"
/// state. It makes `SQL_DBMS_VER` report the spec's "not available", gates
/// every version-dependent capability flag off, and sends `SQL_USER_NAME` to
/// [`session_user_name`]'s connection-string fallbacks.
#[derive(Default)]
struct SessionProbe {
    /// Rendered for `SQL_DBMS_VER`, in the ODBC `##.##.####` form.
    dbms_version: String,
    /// The major version as a number, for capability gating.
    server_major: u32,
    /// Trino's `current_user`, for `SQL_USER_NAME`.
    user: Option<String>,
    /// Trino's `current_timezone()`: the session zone before any
    /// `SET TIME ZONE`, which is `TimeZone=` when given and the coordinator's
    /// default otherwise.
    time_zone: Option<SessionZone>,
}

/// The Trino [`stackable_odbc_core::backend::Backend`] implementation.
///
/// A zero-sized type: it carries no state, serving only as the type parameter
/// that [`stackable_odbc_core::forward_ffi!`] instantiates the generic ODBC C ABI entry
/// points with. All per-connection state lives in `TrinoConnection`.
pub struct TrinoBackend;

/// Everything one ODBC connection owns: the Trino HTTP client, the Tokio
/// runtime every call into it blocks on, and the facts about the session that
/// `SQLGetInfo` and `SQLGetConnectAttr` report.
///
/// One runtime per connection is the whole of the async bridge. Core's
/// `Backend` trait is synchronous and `trino-rust-client` is not, so every
/// client call goes through `conn.runtime.block_on(...)`; never introduce a
/// second runtime, and never `block_on` from inside an async context.
///
/// The three `Arc`-shared fields ([`Liveness`], [`TransactionState`] and, by
/// way of [`TrinoCancelToken`], [`CancelState`]) travel to every statement this
/// connection produces, because a statement is where a lost link, an aborted
/// transaction and a cancelled query are all first seen.
pub struct TrinoConnection {
    pub runtime: Arc<tokio::runtime::Runtime>,
    pub client: Arc<Client>,
    /// The coordinator's version, already rendered in the ODBC `##.##.####`
    /// form `SQL_DBMS_VER` requires. Empty when the probe failed, which is the
    /// ODBC spec's own representation of "not available".
    ///
    /// Captured once at connect rather than per `SQLGetInfo` call: a Trino
    /// coordinator's version cannot change under a live connection, and
    /// `SQLGetInfo` is called often enough by BI tools that a per-call query
    /// would be a visible cost.
    pub dbms_version: String,
    /// The coordinator's major version as a number, for capability gating.
    ///
    /// Several SQL-92 features Trino gained recently, `CORRESPONDING` (475),
    /// `MATCH` and `UNIQUE` (482) and `OVERLAPS` (483), change what
    /// `SQL_SQL92_PREDICATES` and `SQL_SQL92_RELATIONAL_JOIN_OPERATORS` may
    /// honestly claim; the capability-gating logic reads this field to decide.
    ///
    /// `0` when the probe failed, which gates every version-dependent flag
    /// off. Understating capability is the safe direction: a BI tool folds
    /// less than it could, rather than emitting SQL the server rejects.
    pub server_major: u32,
    /// `TimeZone=` from the connection string, sent as `X-Trino-Time-Zone`.
    pub configured_time_zone: Option<SessionZone>,
    /// The session zone `current_timezone()` reported at connect, or UTC when
    /// the probe failed. Without `TimeZone=` this is the coordinator's default.
    pub server_time_zone: SessionZone,
    /// The `DSN` the application connected with, for `SQL_DATA_SOURCE_NAME`.
    ///
    /// Empty when the connection string named no DSN, which is the one case the
    /// spec defines the empty string for: the value "is the value of the DSN
    /// keyword in the connection string passed to the driver", and empty "if
    /// the connection string did not contain the DSN keyword (such as when it
    /// contains the DRIVER keyword)". Both of `run-tests.sh`'s configurations
    /// are covered by that pair.
    ///
    /// Core supplies it through `ConnectParams::dsn()` on both connection
    /// entry points: `SQLDriverConnectW` from the connection string, and
    /// `SQLConnectW` from its *ServerName* argument.
    pub data_source_name: String,
    /// The coordinator this connection was opened against, for
    /// `SQL_SERVER_NAME`.
    ///
    /// The `Host` connection-string value rather than anything read back: the
    /// spec asks for "the name of the server that the data source is associated
    /// with", and the name the application reached the coordinator by is that
    /// name. A coordinator does not report its own hostname, and reporting one
    /// resolved from DNS would name a host the application never used.
    pub server_name: String,
    /// The session's own user, for `SQL_USER_NAME`.
    ///
    /// Trino's `current_user`, read once at connect by [`probe_session`] and
    /// falling back through [`session_user_name`] when the probe failed. The
    /// session cannot move it afterwards: Trino has no set-user response header
    /// and no statement that changes the identity a session runs as, which is
    /// what makes this a connect-time capture rather than a
    /// [`Client::session_snapshot`] read like the catalog.
    pub user_name: String,
    /// The catalog this connection was opened against, from the `Catalog`
    /// connection-string key, or `None` when it named none.
    ///
    /// Reported as `SQL_DATABASE_NAME`, which the spec defines as the current
    /// database in use and treats as the `SQLGetConnectAttr` /
    /// `SQL_ATTR_CURRENT_CATALOG` value. Core's shared default is the empty
    /// string, correct only for a backend that cannot answer. This one can.
    pub catalog: Option<String>,
    /// The most recent `SQLDescribeParam` answer, keyed by the statement it
    /// describes.
    ///
    /// `Backend::describe_param` is called once per *parameter* and receives
    /// no statement handle, so without this a ten-parameter statement would
    /// cost ten round trips to answer what one `DESCRIBE INPUT` already said.
    /// Core walks a statement's parameters consecutively, so a single entry
    /// keyed on the SQL text collapses that to one.
    pub describe_param_cache: Mutex<Option<describe_param::CachedParams>>,
    /// Whether the link to the coordinator has been observed to fail.
    ///
    /// Read by [`Backend::connection_dead`]; written by
    /// [`map_trino_error_on`] from wherever the failure was seen, including a
    /// statement this connection produced. See [`Liveness`].
    pub(crate) liveness: Liveness,
    /// The commit mode and transaction state, shared with every statement this
    /// connection produces. See [`TransactionState`].
    pub(crate) txn: Arc<TransactionState>,
}

/// The commit mode and the state of the session's transaction.
///
/// Shared behind an `Arc` by the connection and every statement it produces,
/// for the same reason [`CancelState`] is: a statement learns things the
/// connection has to know. A `SELECT 1/0` is the case that forces it:
/// `exec_direct` polls only until column metadata arrives, and Trino sends
/// metadata before it has evaluated a row, so a statement that fails at
/// execution time returns `Ok` and reports the failure from `fetch` instead.
/// Without a shared handle the connection would believe an aborted transaction
/// was alive, and answer `SQLEndTran(SQL_COMMIT)` with a commit Trino refuses.
#[derive(Debug)]
pub(crate) struct TransactionState {
    /// Whether the connection is in autocommit mode, which is ODBC's default.
    ///
    /// Written by [`Backend::set_autocommit`] and read by the statement paths,
    /// which open a transaction only when it is off.
    autocommit: AtomicBool,
    /// Whether the open transaction has been aborted by a failed statement.
    ///
    /// Trino aborts the whole transaction on any statement error and then
    /// refuses everything, `COMMIT` included, until a `ROLLBACK`.
    aborted: AtomicBool,
    /// Incremented by every [`Backend::end_tran`] that reaches the wire.
    ///
    /// A statement records the epoch it executed under and compares: ending a
    /// transaction discards the coordinator's result sets, so the page drain
    /// that normally keeps the pooled socket clean would fail instead.
    epoch: AtomicU64,
}

impl Default for TransactionState {
    fn default() -> Self {
        Self {
            // ODBC's default commit mode, which every connection starts in.
            autocommit: AtomicBool::new(true),
            aborted: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
        }
    }
}

impl TransactionState {
    /// Whether the connection is in autocommit mode.
    pub(crate) fn autocommit(&self) -> bool {
        self.autocommit.load(Ordering::SeqCst)
    }

    /// Record the commit mode `SQLSetConnectAttr` asked for.
    pub(crate) fn set_autocommit(&self, enabled: bool) {
        self.autocommit.store(enabled, Ordering::SeqCst);
    }

    /// Whether a failed statement has aborted the open transaction.
    pub(crate) fn aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    /// Record that a statement inside the transaction failed.
    ///
    /// A no-op in autocommit mode, where each statement stands alone and one
    /// failure says nothing about the next.
    ///
    /// Manual-commit mode is not the same as "a transaction is open": one opens
    /// at the first statement that needs it, so there is a window in which this
    /// mode is set and nothing has begun. A failure in that window sets the flag
    /// for a transaction that does not exist yet, which is why [`Self::begun`]
    /// clears it. The alternative, asking whether one is open, is not available
    /// to every caller: a [`TrinoStatement`] holds this state and not the
    /// client.
    pub(crate) fn note_statement_error(&self) {
        if !self.autocommit() {
            self.aborted.store(true, Ordering::SeqCst);
        }
    }

    /// Record that a transaction has just been opened.
    ///
    /// Clears the abort flag, which is a statement about *the transaction now
    /// open* and must not carry a verdict from before there was one.
    ///
    /// Without this, a failing catalog function or `DESCRIBE INPUT` in
    /// manual-commit mode set the flag with nothing open, [`Self::ended`] never
    /// ran to clear it, and the next transaction was born already aborted: its
    /// statements succeeded, and `SQLEndTran(SQL_COMMIT)` then rolled it back
    /// and reported `25S03` for a failure that predated it.
    ///
    /// The epoch is deliberately untouched. It tracks result sets discarded by
    /// a transaction *ending*, and opening one discards nothing.
    pub(crate) fn begun(&self) {
        self.aborted.store(false, Ordering::SeqCst);
    }

    /// The epoch a statement executing now would record.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// End the current transaction's epoch and clear the aborted flag.
    pub(crate) fn ended(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.aborted.store(false, Ordering::SeqCst);
    }

    /// Whether a result set recorded at `epoch` has outlived its transaction.
    pub(crate) fn outlived(&self, epoch: u64) -> bool {
        self.epoch() != epoch
    }
}

impl TrinoConnection {
    /// Whether the session currently holds a Trino transaction id.
    ///
    /// Read from the client rather than tracked here: the client owns the id,
    /// captures it from `X-Trino-Started-Transaction-Id` and clears it on the
    /// response to a `COMMIT`. A second copy here could disagree with the
    /// headers going out.
    pub(crate) fn in_transaction(&self) -> bool {
        self.runtime
            .block_on(self.client.transaction_id())
            .is_active()
    }

    /// The session time zone for a statement about to run.
    ///
    /// Read per statement, because `SET TIME ZONE` changes it after connect and
    /// the client only records that as a session property. See
    /// [`effective_session_zone`] for the order of the sources.
    pub(crate) fn session_zone(&self) -> SessionZone {
        let snapshot = self.runtime.block_on(self.client.session_snapshot());
        effective_session_zone(
            snapshot
                .properties
                .get(TIME_ZONE_ID_PROPERTY)
                .map(String::as_str),
            self.configured_time_zone,
            self.server_time_zone,
        )
    }

    /// Open a transaction if manual-commit mode wants one and none is open.
    ///
    /// Called from the statement paths rather than from
    /// [`Backend::set_autocommit`], because `SQLSetConnectAttr` is not a call
    /// applications expect to block on a round trip, and a transaction opened
    /// there would be held for however long the application takes to run its
    /// first statement.
    ///
    /// The choke point is narrower than the guarantee. Trino carries the
    /// transaction id in a *session* header, so once one is open every request
    /// the client makes joins it, the catalog functions included, and a failing
    /// one aborts the application's transaction. This decides when the window
    /// opens, never who is inside it.
    pub(crate) fn ensure_transaction(&self) -> Result<(), TrinoError> {
        if self.txn.autocommit() || self.in_transaction() {
            return Ok(());
        }
        tracing::debug!("opening a transaction for manual-commit mode");
        self.runtime
            .block_on(self.client.begin_transaction())
            .map_err(|e| map_trino_error_on(&self.liveness, e))?;
        // A fresh transaction has not been aborted, whatever failed before it
        // existed. See `TransactionState::begun`.
        self.txn.begun();
        Ok(())
    }

    /// Record that a statement inside the transaction failed.
    ///
    /// Trino aborts the whole transaction on any statement error, a
    /// `NOT_SUPPORTED` one included, and then refuses everything until a
    /// `ROLLBACK`, `COMMIT` included, which is what makes this flag necessary
    /// rather than merely informative. [`TrinoBackend::end_tran`] reads it to
    /// send the rollback the session needs.
    pub(crate) fn note_statement_error(&self) {
        self.txn.note_statement_error();
    }

    /// Map a client error from a statement this connection is running.
    ///
    /// Delegates the whole classification to [`map_trino_error_on`], so the
    /// single place that decides the SQLSTATE is still the only one; what this
    /// adds is [`TrinoConnection::note_statement_error`], which every statement
    /// failure has to reach for an open transaction to be known dead.
    pub(crate) fn statement_error(&self, e: trino_rust_client::error::Error) -> TrinoError {
        self.note_statement_error();
        map_trino_error_on(&self.liveness, e)
    }
}

/// The state a `SQLCancel` on one thread and the executing statement on
/// another both reach.
///
/// Held behind an `Arc` by both [`TrinoCancelToken`] and the
/// [`TrinoStatement`] the token's statement produced, which is what lets
/// `cancel` communicate with a statement it has no reference to.
#[derive(Debug, Default)]
pub(crate) struct CancelState {
    /// The Trino query id of the work currently in flight, or `None` when
    /// nothing cancellable is running.
    ///
    /// Trino only names a query once the coordinator has accepted it, so this
    /// is empty for the duration of the submitting request. A `SQLCancel`
    /// landing in that window finds nothing to cancel and succeeds, which is
    /// what the spec asks for when there is no processing to interrupt.
    query_id: Mutex<Option<String>>,
    /// Set once a query has been cancelled server-side, and read by the fetch
    /// and teardown paths to keep them off `next_uri`.
    ///
    /// After a server-side cancel, polling `get_next` fails and leaves the
    /// pooled TCP socket carrying residual bytes, which surfaces later as an
    /// unrelated query failing on the same reqwest pool. `cancel` receives a
    /// token rather than the statement, so it cannot clear `next_uri` itself;
    /// the statement observes this flag instead.
    cancelled: AtomicBool,
}

impl CancelState {
    /// Record the query the statement just submitted, and clear any earlier
    /// cancellation.
    ///
    /// Called at the point a statement-producing call learns its query id.
    ///
    /// The reset keeps a live query off a stale one's teardown, and this is the
    /// one point that knows a new query has begun. No reachable path arrives
    /// with a cancellation pending: core mints a new token at every
    /// statement-producing call, so a re-execute gets a fresh [`CancelState`]
    /// whose flag is already clear. The clear is explicit anyway, because
    /// nothing else would notice if that stopped holding.
    pub(crate) fn begin_query(&self, query_id: String) {
        self.cancelled.store(false, Ordering::SeqCst);
        match self.query_id.lock() {
            Ok(mut slot) => *slot = Some(query_id),
            // A poisoned lock means a panic while the slot was held. Losing the
            // id costs cancellability for this query; it must not also fail the
            // query, which is running perfectly well.
            Err(_) => {
                tracing::warn!("cancel state was poisoned; this query will not be cancellable")
            }
        }
    }

    /// Whether the statement's query has been cancelled server-side.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// The value [`Backend::cancel`] receives, and the only handle it gets on the
/// query it is asked to interrupt.
///
/// The client and runtime are captured from the connection at construction
/// rather than resolved inside `cancel`, which is the rule
/// [`Backend::cancel_token`] states: MariaDB's ODBC-401 assembled its cancel
/// channel lazily, after the originating connection's TLS settings were gone,
/// and silently failed to cancel encrypted connections.
pub struct TrinoCancelToken {
    client: Arc<Client>,
    runtime: Arc<tokio::runtime::Runtime>,
    state: Arc<CancelState>,
    /// The connection's liveness flag: `cancel` issues its own `DELETE`, so it
    /// is one more place a lost link can first be observed.
    liveness: Liveness,
}

/// Builds a `TrinoConnection` that performs no network I/O.
///
/// `ClientBuilder::build` only assembles a `reqwest::Client` (URL parsing,
/// timeout config), and building a `tokio::runtime::Runtime` is a local
/// operation; neither talks to a server. Validation happens in the separate
/// `validate_connection` call [`TrinoBackend::connect`] makes afterwards.
///
/// Every capability declaration takes a `&TrinoConnection`, so the offline
/// tests that assert what this driver reports need one. They assert values that
/// do not depend on the coordinator, which is what this stands in for.
#[cfg(test)]
pub(crate) fn disconnected_trino_conn() -> TrinoConnection {
    disconnected_trino_conn_with_catalog(None)
}

/// [`disconnected_trino_conn`] with a `Catalog` connection-string value, for
/// the tests that assert what [`TrinoBackend::current_catalog`] feeds to
/// `SQL_ATTR_CURRENT_CATALOG` and `SQL_DATABASE_NAME`. Those two are only
/// interesting when there is a catalog to report.
#[cfg(test)]
pub(crate) fn disconnected_trino_conn_with_catalog(catalog: Option<&str>) -> TrinoConnection {
    let client = ClientBuilder::new("test", "localhost")
        .port(8080)
        .build()
        .expect("ClientBuilder::build performs no I/O and cannot fail here");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Runtime::build performs no I/O and cannot fail here");
    TrinoConnection {
        runtime: Arc::new(runtime),
        client: Arc::new(client),
        // No live server was contacted, so no version was probed either, so
        // this mirrors the "probe failed" state `TrinoBackend::connect` would
        // leave behind if `fetch_server_version` could not reach a coordinator.
        dbms_version: String::new(),
        server_major: 0,
        configured_time_zone: None,
        server_time_zone: SessionZone::UTC,
        // The three identity strings, matching the client built above rather
        // than left empty: `TrinoBackend::connect` derives the first two
        // without reaching the coordinator, so a fabricated connection that
        // left them blank would let `SQL_SERVER_NAME` and `SQL_USER_NAME`
        // regress to core's non-answer with the snapshot still passing.
        //
        // The DSN is the exception, and its emptiness is defined rather than
        // missing: nothing here connected by DSN, which is the one case the
        // spec gives the empty string to.
        data_source_name: String::new(),
        server_name: "localhost".to_string(),
        user_name: "test".to_string(),
        // `None` is the `SQL_DATABASE_NAME` / `SQL_ATTR_CURRENT_CATALOG`
        // "not available" case, which both readers render as the empty string.
        catalog: catalog.map(str::to_string),
        describe_param_cache: Mutex::new(None),
        // Nothing has been attempted, so nothing has been observed to fail,
        // which is `SQL_CD_FALSE`, "not known to be dead".
        liveness: Liveness::default(),
        // Autocommit, and no transaction: this connection reaches no
        // coordinator, so none can be opened on it.
        txn: Arc::new(TransactionState::default()),
    }
}

/// One ODBC statement handle: the SQL, the result set's column metadata, the
/// page of rows currently buffered, and the link back to the connection that
/// produced it.
///
/// Trino streams a result set as a chain of pages joined by `next_uri`, so a
/// statement holds one page at a time and fetches the next on demand. Three
/// consequences shape the fields below. The client, runtime and `next_uri` must
/// outlive the call that created the statement, so they are held here rather
/// than borrowed. Trino sends column metadata on one page only, so
/// `raw_columns` keeps it for every later page, spooled ones included. And a
/// page fetch is where a lost link, an aborted transaction and a cancelled
/// query are usually first seen, so `liveness`, `txn` and `cancel_state` are
/// shared back to the connection.
///
/// Every one of those five is `None` for a statement that reaches no network:
/// a prepared-but-unexecuted handle, and the catalog result sets core builds in
/// memory.
pub struct TrinoStatement {
    /// SQL stored by SQLPrepare, consumed by SQLExecute.
    pending_sql: Option<String>,
    /// Column metadata (available from the first Trino response page).
    pub(crate) columns: Vec<ColumnDescriptor>,
    /// Column types from Trino (needed for converting subsequent pages).
    trino_types: Vec<(String, trino_rust_client::TrinoTy)>,
    /// The session time zone at execution, which every page of this result
    /// set is converted in, so one result set never mixes two zones.
    session_zone: SessionZone,
    /// Trino's own column metadata for the result set, kept because a spooled
    /// segment is decoded against it and Trino sends it on one page only.
    ///
    /// Empty for a statement that reaches no network: the prepared-but-unexecuted
    /// handle and the in-memory catalog results.
    pub(crate) raw_columns: Vec<trino_rust_client::models::Column>,
    /// Current in-memory batch of converted rows.
    pub(crate) batch: Vec<Vec<ColumnValue>>,
    /// The `(row, column)` cells of the current batch, both zero-based, whose
    /// conversion dropped fractional-seconds digits.
    ///
    /// Recorded at conversion time because that is the only point the wire text
    /// still exists, and read by `get_data` to arm the `01S07` that
    /// `take_value_warning` hands back. A set rather than a flag per cell: only
    /// a `time`/`timestamp` column declared beyond nine fractional digits can
    /// put anything in it, so it is empty for all but a few result sets, and an
    /// empty set costs no allocation.
    pub(crate) truncated_cells: std::collections::HashSet<(usize, usize)>,
    /// The warning the last `get_data` armed, cleared by `take_value_warning`.
    pub(crate) pending_value_warning: Option<ValueWarning>,
    /// Position within the current batch (0 = before first row).
    batch_cursor: usize,
    /// Set once a page fetch has failed. The result set is then unusable: the
    /// rows of the last good page must not be readable, and a further fetch
    /// must report an error rather than a spurious `NoData`.
    pub(crate) fetch_failed: bool,
    /// URL for the next page of results from Trino, or None if exhausted.
    next_uri: Option<String>,
    /// Trino query ID for cancellation via DELETE /v1/query/{id}.
    query_id: Option<String>,
    /// Shared reference to the Trino HTTP client (for fetching next pages).
    client: Option<Arc<Client>>,
    /// Shared reference to the tokio runtime (for block_on in fetch).
    runtime: Option<Arc<tokio::runtime::Runtime>>,
    /// The half of the cancel token this statement can see.
    ///
    /// `None` for the statements built entirely in memory (the catalog
    /// results and `tables_list_table_types`), which hold no `next_uri` and so
    /// have nothing for a cancellation to stop.
    pub(crate) cancel_state: Option<Arc<CancelState>>,
    /// The connection's transaction state, shared so this statement can both
    /// report a failure that aborts the transaction and tell whether one ended
    /// under it.
    ///
    /// `None` for the statements built entirely in memory, which reach no
    /// coordinator and hold no `next_uri`.
    pub(crate) txn: Option<Arc<TransactionState>>,
    /// The transaction epoch this statement executed under, compared against
    /// [`TransactionState::epoch`] by `close_cursor`.
    pub(crate) txn_epoch: u64,
    /// The connection's liveness flag, for the page fetches this statement
    /// issues itself. `None` alongside `client` and `runtime`, for the
    /// statements built entirely in memory, which reach no network.
    pub(crate) liveness: Option<Liveness>,

    // --- Profiling counters (always present; ~48 bytes, negligible overhead) ---
    /// Total number of Trino REST API pages fetched for this query.
    page_count: u32,
    /// Number of pages that contained zero data rows (Trino planning/empty pages).
    empty_page_count: u32,
    /// Total number of data rows fetched across all pages.
    total_rows_fetched: u64,
    /// Cumulative wall time spent in HTTP calls (`block_on(client.get_next(...))`).
    total_fetch_time: std::time::Duration,
    /// Cumulative wall time spent in `convert_rows()` (clone + JSON → ColumnValue).
    total_convert_time: std::time::Duration,
}

#[derive(Debug, Snafu)]
pub enum TrinoError {
    #[snafu(display("Trino error: {message}"))]
    General { message: String },
    #[snafu(display("Tokio runtime error: {source}"))]
    Runtime { source: std::io::Error },
    #[snafu(display("Missing parameter: {name}"))]
    MissingParam { name: String },
    #[snafu(display("{feature} is not implemented"))]
    NotImplemented { feature: String },
    /// A usable connection to Trino could not be established.
    ///
    /// Produced only by [`connection_failed`], called from
    /// [`validate_connection`], which is the only place that runs before the
    /// ODBC connection exists and so the only place 08001 is the correct
    /// SQLSTATE.
    ///
    /// The failure it restates is kept whole, as the source, and never
    /// flattened with `to_string()`. Half the errors reaching it are
    /// [`TrinoError::Query`], whose own `Display` is empty by design because
    /// core walks its `source` instead, so flattening yields the bare words
    /// "query failed" and discards both the cause and Trino's error code.
    /// `native_error` is lifted out of the restated error for the same reason:
    /// `SQLGetDiagRec` reads it from the record, not from the chain.
    #[snafu(display("connection failed"))]
    ConnectionFailed {
        source: Box<TrinoError>,
        native_error: i32,
    },
    /// The link to the Trino coordinator failed while a request was in flight.
    ///
    /// This is 08S01, not 08001: `TrinoBackend::connect` performs no network
    /// I/O (it only builds the HTTP client), so by the time any request can
    /// fail the ODBC connection is already established, and 08001 is reserved
    /// by the spec for the connection functions.
    #[snafu(display("Communication link failure: {message}"))]
    CommunicationLinkFailure { message: String },
    /// The HTTP request to Trino exceeded the configured timeout.
    #[snafu(display("Query timed out: {message}"))]
    QueryTimeout { message: String },
    /// Trino rejected the request with an authentication/authorization error.
    #[snafu(display("Authentication failed: {message}"))]
    AuthFailure { message: String },
    /// Authentication configuration is invalid (e.g. a bearer token supplied
    /// over plain HTTP, or both a password and a token). Maps to SQLSTATE 28000.
    #[snafu(display("{message}"))]
    AuthConfig { message: String },
    /// A failure from `trino-rust-client` that [`map_trino_error`] does not
    /// classify into one of the specific variants above.
    ///
    /// The client error is kept as the cause rather than flattened into a
    /// string, and `native_error` carries Trino's own error code when the
    /// coordinator supplied one. `SQLGetDiagRec` reports that code verbatim
    /// through `NativeErrorPtr`, where it is the only value an application can
    /// act on; every failure reporting `0` tells it nothing.
    ///
    /// The message does not interpolate `source`: core walks the whole causal
    /// chain when it builds the diagnostic record, so doing both would print
    /// the client error twice.
    #[snafu(display("query failed"))]
    Query {
        source: QueryCause,
        native_error: i32,
    },
    /// The query was cancelled while this request was in flight.
    ///
    /// Maps to `HY008`, which the spec defines for exactly this case:
    /// "the function was called, and before it completed execution,
    /// `SQLCancel` ... was called on the StatementHandle from a different
    /// thread in a multithreaded application". That clause carries no `(DM)`
    /// annotation, so it is the driver's to report, not the Driver Manager's.
    ///
    /// Two paths produce it, and both are needed. A cancel landing while a page
    /// request is in flight is recognised from Trino's own `USER_CANCELED`
    /// error code, in [`map_trino_error`]; the server's verdict needs no
    /// cross-thread ordering and also covers a query killed by someone else,
    /// such as `CALL system.runtime.kill_query`. A cancel landing *between*
    /// requests fails no response, so the next `fetch` sees only
    /// [`CancelState::is_cancelled`] and builds the error from
    /// [`cancelled_between_requests`].
    #[snafu(display("query was cancelled"))]
    OperationCancelled {
        source: QueryCause,
        native_error: i32,
    },
    /// An error core itself produced.
    ///
    /// `Backend::Error` is bounded by `From<OdbcError>` so that a defaulted
    /// trait body can construct an error and still name `Self::Error`. This is
    /// that conversion's landing site. It wraps rather than flattens: the
    /// `From<TrinoError> for OdbcError` direction unwraps it unchanged, so the
    /// SQLSTATE core chose survives a round trip through this type instead of
    /// being degraded to `HY000`.
    #[snafu(display("{source}"))]
    Odbc { source: OdbcError },
}

impl From<OdbcError> for TrinoError {
    fn from(source: OdbcError) -> Self {
        TrinoError::Odbc { source }
    }
}

impl From<TrinoError> for OdbcError {
    fn from(e: TrinoError) -> Self {
        use stackable_odbc_core::types::SqlState;
        match e {
            // Unwrapped, not re-wrapped: this is the other half of
            // `From<OdbcError> for TrinoError`, and preserving the SQLSTATE
            // core already chose is the whole point of that variant.
            TrinoError::Odbc { source } => source,
            TrinoError::Query {
                source,
                native_error,
            } => OdbcError::general("query failed", SqlState::general_error())
                .with_native_error(native_error)
                .with_source(source),
            TrinoError::NotImplemented { ref feature } => OdbcError::NotImplemented {
                feature: feature.clone(),
            },
            TrinoError::ConnectionFailed {
                source,
                native_error,
            } => OdbcError::general(
                "connection failed",
                SqlState::client_unable_to_establish_connection(),
            )
            .with_native_error(native_error)
            .with_source(source),
            TrinoError::CommunicationLinkFailure { ref message } => {
                OdbcError::general(message.clone(), SqlState::communication_link_failure())
            }
            TrinoError::QueryTimeout { ref message } => {
                OdbcError::general(message.clone(), SqlState::timeout_expired())
            }
            TrinoError::AuthFailure { ref message } => {
                OdbcError::general(message.clone(), SqlState::invalid_auth_spec())
            }
            TrinoError::AuthConfig { ref message } => {
                OdbcError::general(message.clone(), SqlState::invalid_auth_spec())
            }
            // `SqlState::new` rather than a named constructor: core has none
            // for HY008, because it documents HY008 as never returned by a
            // driver ("not applicable; the `Backend` trait is synchronous").
            // Cross-thread `SQLCancel` made that false. See the CHANGELOG.
            TrinoError::OperationCancelled {
                source,
                native_error,
            } => OdbcError::general("query was cancelled", SqlState::new(SQL_STATE_CANCELLED))
                .with_native_error(native_error)
                .with_source(source),
            _ => OdbcError::general(e.to_string(), SqlState::general_error()),
        }
    }
}

/// Decide the client `Auth` from the resolved connection parameters.
///
/// - token + password    -> Err (ambiguous authentication)
/// - token + !secure     -> Err (a bearer token must not travel over plain HTTP)
/// - token + secure      -> Jwt
/// - no token + secure   -> Basic(user, password): Basic even when no
///   password is supplied, as `Basic(user, None)`
/// - no token + !secure  -> None (user-only `X-Trino-User` header; a password
///   supplied over HTTP is dropped with a warning by `connect`, not here)
fn resolve_auth(
    secure: bool,
    password: Option<&str>,
    access_token: Option<&str>,
    external: bool,
    may_prompt: bool,
) -> Result<AuthChoice, TrinoError> {
    match (external, access_token, password) {
        (true, Some(_), _) | (true, _, Some(_)) => Err(TrinoError::AuthConfig {
            message: "ExternalAuthentication cannot be combined with a password or an access \
                      token; provide only one"
                .into(),
        }),
        (true, None, None) if !secure => Err(TrinoError::AuthConfig {
            message: "ExternalAuthentication requires Protocol=https; the bearer token it \
                      obtains will not be sent over plain HTTP"
                .into(),
        }),
        // The application passed `SQL_DRIVER_NOPROMPT`, or something else in
        // the stack forbade prompting. `SQL_DRIVER_NOPROMPT`'s own clause says
        // a driver without enough information to connect returns `SQL_ERROR`,
        // and an interactive login is exactly the information we lack.
        (true, None, None) if !may_prompt => Err(TrinoError::AuthConfig {
            message: "ExternalAuthentication needs to show a login URL, and this connection \
                      was made with SQL_DRIVER_NOPROMPT; supply AccessToken instead"
                .into(),
        }),
        (true, None, None) => Ok(AuthChoice::External),
        (false, Some(_), Some(_)) => Err(TrinoError::AuthConfig {
            message: "both a password and an access token were supplied; provide only one".into(),
        }),
        (false, Some(_), None) if !secure => Err(TrinoError::AuthConfig {
            message: "an access token requires Protocol=https; it will not be sent over plain HTTP"
                .into(),
        }),
        (false, Some(_), None) => Ok(AuthChoice::Jwt),
        // No token: Basic over HTTPS, even with no password, as
        // `Basic(user, None)`; user-only over HTTP.
        (false, None, _) if secure => Ok(AuthChoice::Basic),
        (false, None, _) => Ok(AuthChoice::None),
    }
}

/// Which authentication the connection parameters select.
///
/// Deciding is kept apart from constructing because `Auth::OAuth2` is not built
/// per connection: it carries the shared token cache below, so `connect` looks
/// one up rather than minting a second interactive login. Keeping this a plain
/// decision leaves [`resolve_auth`] pure and directly testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthChoice {
    /// No `Authorization` header; the user travels as `X-Trino-User` alone.
    None,
    Basic,
    Jwt,
    External,
}

/// The identity an OAuth 2.0 token was issued for.
///
/// The coordinator and the user are the most this driver can know: the real
/// identity is decided by the identity provider during the browser flow and is
/// never visible here. Keying on what the application asked for is what stops
/// two connections with different credentials sharing one token.
#[derive(Debug, PartialEq, Eq, Hash)]
struct OAuth2Key {
    secure: bool,
    host: String,
    port: u16,
    /// Usually `None`, because `ExternalAuthentication` makes `User` optional and the
    /// identity provider decides. Kept in the key because a connection that
    /// *does* name one is asking for a different session, and must not be
    /// served from the login of a connection that did not.
    user: Option<String>,
}

/// One interactive login per identity, for the life of the process.
///
/// The client caches the bearer token in the `Arc<OAuth2State>` behind an
/// `Auth`, so clones of one `Auth` share a login and a second
/// `Auth::new_oauth2` means a second browser. This driver builds a `Client` per
/// connection, so without this a pool warming ten connections would open ten
/// browsers.
///
/// Expiry needs no handling: a stale token yields a `401`, and the client
/// re-runs the flow and re-caches behind the same `Arc`.
static OAUTH2_LOGINS: OnceLock<Mutex<HashMap<OAuth2Key, Auth>>> = OnceLock::new();

/// The shared `Auth` for `key`, running the interactive flow only the first time.
fn oauth2_auth(
    key: OAuth2Key,
    prompter: Arc<dyn Prompter>,
    poll_timeout: Duration,
) -> Result<Auth, TrinoError> {
    let logins = OAUTH2_LOGINS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut logins = logins.lock().map_err(|_| {
        // Hand-built: a poisoned mutex is an internal invariant violation that
        // never came from the client, which is what this exception is for.
        OdbcError::general(
            "the OAuth2 login cache is poisoned",
            stackable_odbc_core::types::SqlState::general_error(),
        )
    })?;

    if let Some(auth) = logins.get(&key) {
        tracing::debug!(host = key.host, port = key.port, "reusing the OAuth2 login");
        return Ok(auth.clone());
    }

    let auth = Auth::new_oauth2_with_config(OAuth2Config {
        handler: Arc::new(ClientRedirect::new(prompter)),
        poll_timeout,
        ..OAuth2Config::default()
    });
    logins.insert(key, auth.clone());
    Ok(auth)
}

impl Backend for TrinoBackend {
    type CancelToken = TrinoCancelToken;
    type Connection = TrinoConnection;
    type Error = TrinoError;
    type Statement = TrinoStatement;

    /// How this driver shows an interactive OAuth 2.0 login URL.
    ///
    /// Declaring it says only what the driver *could* do. Whether a given
    /// connect may use it is core's decision, from `SQLDriverConnect`'s
    /// *DriverCompletion*, and `connect` reads the answer back from
    /// [`ConnectParams::prompter`] rather than calling this.
    fn prompter() -> Option<Arc<dyn Prompter>> {
        Some(Arc::new(BrowserPrompter))
    }

    /// The DSN setup dialog the ODBC Administrator's **Add…** and
    /// **Configure…** buttons display.
    ///
    /// See the `backend::setup` module for how it is presented, and why the
    /// dialog is `packaging/windows/configure-dsn.ps1` rather than a second
    /// implementation in Rust.
    fn configure_dsn(
        hwnd_parent: *mut std::ffi::c_void,
        request: ConfigRequest,
        attributes: HashMap<String, String>,
    ) -> Result<Option<HashMap<String, String>>, SetupError> {
        setup::configure_dsn(hwnd_parent, request, attributes)
    }

    fn connect(params: &ConnectParams) -> Result<TrinoConnection, TrinoError> {
        let p = types::connect_params::TrinoConnectParams::try_from(params)?;

        let request_timeout = request_timeout(params.connection_timeout(), p.query_timeout());
        let login_timeout = login_deadline(params.login_timeout());

        tracing::debug!(
            host = p.host(),
            port = p.port(),
            user = p.user(),
            secure = p.secure(),
            tls_verification = ?p.tls_verification(),
            request_timeout_secs = request_timeout.as_secs(),
            login_timeout_secs = login_timeout.map(|d| d.as_secs()),
            "TrinoBackend::connect"
        );

        // Over plain HTTP, Trino uses the X-Trino-User header set by ClientBuilder::new.
        // Basic auth (password) is only sent over HTTPS: Trino rejects passwords over HTTP
        // even when allow-insecure-over-http=true is configured.
        // `source` is what Trino's query history and its resource-group rules
        // see; `client_tags` is what those rules match on. Both are set before
        // anything else so a query is attributable even if the rest fails.
        // No user means `ExternalAuthentication` or an access token: the login
        // or the token decides who the session runs as, and `X-Trino-User` is
        // left off so Trino takes the user from the authenticated identity
        // rather than reading an invented name as an impersonation attempt.
        let mut builder = match p.user() {
            Some(user) => ClientBuilder::new(user, p.host()),
            None => ClientBuilder::without_user(p.host()),
        }
        .port(p.port())
        .secure(p.secure())
        .source(p.source())
        .client_tags(p.client_tags().clone())
        .client_request_timeout(request_timeout);
        // `None` here means either that this driver declared no prompter or
        // that the application passed `SQL_DRIVER_NOPROMPT`. Core does not
        // distinguish the two, and neither does anything below.
        let prompter = params.prompter();
        let auth = match resolve_auth(
            p.secure(),
            p.password(),
            p.access_token(),
            p.external_authentication(),
            prompter.is_some(),
        )? {
            AuthChoice::External => {
                if params.login_timeout().is_some() {
                    tracing::warn!(
                        external_auth_timeout_secs = p.external_auth_timeout().as_secs(),
                        "SQL_ATTR_LOGIN_TIMEOUT is not applied to an interactive OAuth2 login: \
                         it waits on a person, not on the data source. The login is bounded by \
                         ExternalAuthenticationTimeout instead."
                    );
                }
                let prompter = prompter.ok_or_else(|| TrinoError::AuthConfig {
                    message: "ExternalAuthentication was selected without a prompter".into(),
                })?;
                Some(oauth2_auth(
                    OAuth2Key {
                        secure: p.secure(),
                        host: p.host().to_string(),
                        port: p.port(),
                        user: p.user().map(str::to_string),
                    },
                    prompter,
                    p.external_auth_timeout(),
                )?)
            }
            AuthChoice::Jwt => p.access_token().map(|t| Auth::Jwt(t.to_string())),
            // Only reachable when `ExternalAuthentication` is off, which is
            // exactly when `User` was required, so the name is always present.
            AuthChoice::Basic => p
                .user()
                .map(|user| Auth::Basic(user.to_string(), p.password().map(str::to_string))),
            AuthChoice::None => None,
        };
        match auth {
            Some(auth) => {
                builder = builder.auth(auth).auth_http_insecure(false);
            }
            None => {
                if !p.secure() && p.password().is_some() {
                    tracing::warn!(
                        "Password was supplied but Protocol is http; it will not be sent. \
                         Use Protocol=https to authenticate with a password."
                    );
                }
            }
        }

        if let Some(cat) = p.catalog() {
            builder = builder.catalog(cat);
        }
        if let Some(sch) = p.schema() {
            builder = builder.schema(sch);
        }

        // Set unconditionally where the client's own default is what an unset
        // key should mean, and conditionally where it is not: calling
        // `properties` with an empty map is the same as not calling it, but
        // `max_attempt(0)` is not the same as leaving the client's budget
        // alone.
        if !p.session_properties().is_empty() {
            builder = builder.properties(p.session_properties().clone());
        }
        if !p.extra_credentials().is_empty() {
            builder = builder.extra_credentials(p.extra_credentials().clone());
        }
        if !p.resource_estimates().is_empty() {
            builder = builder.resource_estimates(p.resource_estimates().clone());
        }
        if let Some(path) = p.path() {
            builder = builder.path(path);
        }
        if let Some(info) = p.client_info() {
            builder = builder.client_info(info);
        }
        if let Some(token) = p.trace_token() {
            builder = builder.trace_token(token);
        }
        // Impersonation: `X-Trino-User` becomes this, while the credentials
        // stay those of `User`. Session state accumulates per client, so one
        // ODBC connection per impersonated user is what keeps a `SET SESSION`
        // made for one from reaching another.
        if let Some(session_user) = p.session_user() {
            builder = builder.session_user(session_user);
        }
        if let Some(locale) = p.locale() {
            builder = builder.locale(locale);
        }
        if !p.roles().is_empty() {
            builder = builder.roles(p.roles().clone());
        }
        if let Some(tz) = p.time_zone() {
            builder = builder.timezone(tz);
        }
        // A name the client manages is rejected by `build` below, rather than
        // sent alongside the client's own value: `reqwest` appends, so the
        // request would carry both.
        if !p.extra_headers().is_empty() {
            builder = builder.extra_headers(p.extra_headers().clone());
        }
        if !p.client_capabilities().is_empty() {
            builder = builder.client_capabilities(p.client_capabilities().clone());
        }
        if let Some(url) = p.proxy() {
            // `Proxy::all` is where a `socks5://` URL is refused, and it
            // phrases that better than a check here would.
            let mut proxy = Proxy::all(url).map_err(|e| TrinoError::General {
                message: format!(
                    "invalid value for {}: {e}",
                    types::connect_params::PARAM_PROXY
                ),
            })?;
            if let Some((user, password)) = p.proxy_credentials() {
                proxy = proxy.basic_auth(user, password);
            }
            builder = builder.proxy(proxy);
        }
        if p.compression_disabled() {
            builder = builder.compression_disabled(true);
        }
        if let Some(attempts) = p.max_attempts() {
            builder = builder.max_attempt(attempts);
        }
        if let Some(encoding) = p.spooling_encoding() {
            // Spooled pages are decoded by `Client::decode_page` in
            // `execute.rs`; the catalog paths go through `get_all`, which
            // resolves them itself.
            tracing::debug!(encoding = %encoding, "advertising Trino's spooled protocol");
            builder = builder.spooling_encoding(encoding);
        }

        if p.secure() {
            match p.tls_verification() {
                TlsVerification::None => tracing::warn!(
                    "TlsVerify=false: TLS certificate verification is disabled. \
                     The connection is encrypted but not authenticated, so it is \
                     vulnerable to man-in-the-middle attacks. Use Certificate=<pem> \
                     to verify against a private CA instead."
                ),
                // Still authenticated, just not to a name, so this is a
                // narrower compromise than `None` and gets a quieter notice.
                TlsVerification::CaOnly => tracing::warn!(
                    "TlsVerify=ca: the certificate chain is verified but the hostname \
                     is not, so a certificate this CA issued for any name is accepted."
                ),
                _ => {}
            }
            builder = builder.tls_verification(p.tls_verification());

            // One `Ssl` carries both: a private CA to verify the coordinator
            // against, and this client's own certificate for mutual TLS. They
            // are independent, and either may be set alone.
            let mut ssl = Ssl::new();
            let mut ssl_configured = false;
            if let Some(cert_path) = p.certificate() {
                let root_cert =
                    Ssl::read_pem(&cert_path.to_owned()).map_err(|e| TrinoError::General {
                        message: format!("failed to read certificate at {cert_path}: {e}"),
                    })?;
                ssl = ssl.root_cert(root_cert);
                ssl_configured = true;
            }
            if let Some(identity_path) = p.client_certificate() {
                let identity = trino_rust_client::ssl::Identity::read_pem(
                    &identity_path.to_owned(),
                )
                .map_err(|e| TrinoError::General {
                    message: format!("failed to read client certificate at {identity_path}: {e}"),
                })?;
                ssl = ssl.identity(identity);
                ssl_configured = true;
            }
            if ssl_configured {
                builder = builder.ssl(ssl);
            }
        }

        // Flattened, because this is where a TLS trust store the client cannot
        // assemble surfaces. `reqwest::ClientBuilder::build` reports that as a
        // bare `builder error`, which the client wraps as `Error::HttpError`,
        // and the reason a certificate was refused sits one `source()` down.
        let client = builder.build().map_err(|e| TrinoError::General {
            message: format!("failed to build Trino client: {}", flatten_causes(&e)),
        })?;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| TrinoError::Runtime { source: e })?;

        let mut conn = TrinoConnection {
            runtime: Arc::new(runtime),
            client: Arc::new(client),
            dbms_version: String::new(),
            server_major: 0,
            configured_time_zone: p.time_zone().map(SessionZone::Named),
            server_time_zone: SessionZone::UTC,
            // Core supplies the DSN on both connection entry points, so this is
            // the whole of `SQL_DATA_SOURCE_NAME`: absent means the application
            // connected by driver rather than by DSN, which is the case the
            // spec makes the empty string.
            data_source_name: params.dsn().unwrap_or_default().to_string(),
            server_name: p.host().to_string(),
            // Filled in below, from the coordinator. Not `p.user()` here: that
            // would be the login name, and the point of the probe is that the
            // two differ.
            user_name: String::new(),
            catalog: p.catalog().map(str::to_owned),
            describe_param_cache: Mutex::new(None),
            liveness: Liveness::default(),
            txn: Arc::new(TransactionState::default()),
        };
        validate_connection(&conn, p.catalog(), login_timeout)?;
        let probe = probe_session(&conn);
        conn.dbms_version = probe.dbms_version;
        conn.server_major = probe.server_major;
        if let Some(zone) = probe.time_zone {
            conn.server_time_zone = zone;
        }
        conn.user_name = session_user_name(probe.user.as_deref(), p.session_user(), p.user());
        Ok(conn)
    }

    /// Rolls back an open transaction before dropping the connection.
    ///
    /// An abandoned transaction stays open on the coordinator until Trino's own
    /// idle timeout, holding whatever it has locked. A failure here is logged
    /// rather than returned: the application is disconnecting, and there is
    /// nothing it could do with the error.
    fn disconnect(conn: &mut TrinoConnection) -> Result<(), TrinoError> {
        tracing::debug!("TrinoBackend::disconnect");
        if conn.in_transaction()
            && let Err(e) = Self::end_tran(conn, false)
        {
            tracing::warn!(
                error = %e,
                "failed to roll back on disconnect; the transaction stays open on the \
                 coordinator until its idle timeout"
            );
        }
        Ok(()) // runtime drops on its own
    }

    fn browse_connect_attrs() -> Cow<'static, [Cow<'static, str>]> {
        Cow::Borrowed(&[
            Cow::Borrowed("host"),
            Cow::Borrowed("port"),
            Cow::Borrowed("user"),
        ])
    }

    /// Commits or rolls back the session's transaction, over Trino's own
    /// `COMMIT` / `ROLLBACK` and the `X-Trino-Transaction-Id` header the client
    /// tracks.
    ///
    /// Returns early with no I/O when nothing is open: Trino answers
    /// `NOT_IN_TRANSACTION` there, while `SQLEndTran`'s page requires
    /// `SQL_SUCCESS` when no transaction is active.
    ///
    /// This is one of a group that must agree, since each is separately
    /// observable: [`Backend::txn_capable`] (`SQL_TC_DML`),
    /// [`Backend::default_txn_isolation`] and
    /// [`Backend::txn_isolation_options`] (both `SQL_TXN_READ_UNCOMMITTED`,
    /// the only level every catalog accepts), [`Backend::set_autocommit`],
    /// and [`Backend::cursor_commit_behavior`] / `cursor_rollback_behavior`
    /// (both `Close`, measured).
    fn end_tran(conn: &TrinoConnection, commit: bool) -> Result<(), TrinoError> {
        tracing::debug!(commit, "TrinoBackend::end_tran");
        if !conn.in_transaction() {
            // Nothing is open, so nothing is aborted. Clearing here as well as
            // in `ensure_transaction` keeps the flag's meaning ("the currently
            // open transaction has been aborted") true at every point rather
            // than only where it is read.
            conn.txn.begun();
            return Ok(());
        }

        // Read before `ended()` clears it.
        //
        // Trino refuses a COMMIT on an aborted transaction and leaves the id in
        // place, so the session stays wedged until something rolls back. A
        // rollback is therefore what goes out, and the commit is reported as
        // the failure it is. Telling an application its writes landed when they
        // were discarded is the one outcome to avoid.
        let aborted = conn.txn.aborted();

        // Every open result set on this connection dies with the transaction,
        // so the epoch moves before the wire call rather than after: a
        // `close_cursor` racing this must not drain pages the coordinator is
        // already discarding.
        conn.txn.ended();
        let result = if commit && !aborted {
            conn.runtime.block_on(conn.client.commit())
        } else {
            conn.runtime.block_on(conn.client.rollback())
        };
        result.map_err(|e| map_trino_error_on(&conn.liveness, e))?;

        if aborted && commit {
            // `25S03`, not `HY000`, and the difference is observable.
            // `SQLEndTran`'s Suspended State section names `25S03`, `40001`,
            // `40002` and `HYC00` as the four SQLSTATEs that confirm the
            // transaction did not complete; any other one leaves the Driver
            // Manager holding the connection in a suspended state, where only
            // read-only functions work until `SQLDisconnect`. The rollback
            // above left this connection perfectly usable, so suspending it
            // would be a worse outcome than the failed commit itself.
            return Err(OdbcError::general(
                "the transaction was rolled back: Trino aborted it when an earlier \
                 statement failed, and refuses to commit an aborted transaction",
                SqlState::transaction_rolled_back(),
            )
            .into());
        }
        Ok(())
    }

    /// Trino has no manual-commit session mode, so this records the mode and
    /// issues nothing. The transaction opens at the first statement that needs
    /// one; see `TrinoConnection::ensure_transaction`.
    ///
    /// Switching *to* autocommit commits what is open first, which the
    /// `SQL_ATTR_AUTOCOMMIT` page requires of a driver whose data source has
    /// no autocommit mode of its own.
    ///
    /// The new mode is recorded whatever that commit did, and the commit's
    /// failure is reported afterwards. By the time [`Backend::end_tran`] can
    /// fail it has already moved the epoch and cleared the abort flag, and in
    /// the case that fails most often, a commit on a transaction Trino aborted,
    /// it has also sent the rollback: the transaction is gone either way. An
    /// early return would leave this connection in manual-commit mode with
    /// nothing open while the application had been told the switch failed, so
    /// the next statement would silently open a transaction nobody asked for.
    fn set_autocommit(conn: &TrinoConnection, enabled: bool) -> Result<(), TrinoError> {
        tracing::debug!(enabled, "TrinoBackend::set_autocommit");
        let ended = if enabled && conn.in_transaction() {
            Self::end_tran(conn, true)
        } else {
            Ok(())
        };
        conn.txn.set_autocommit(enabled);
        ended
    }

    /// Trino names a query only once the coordinator accepts it, so the token
    /// is the empty shared slot [`Backend::cancel_token`] describes for exactly
    /// that case: the client and runtime are captured here, and whichever
    /// statement-producing call submits the query fills in the id.
    fn cancel_token(conn: &TrinoConnection) -> TrinoCancelToken {
        tracing::debug!("TrinoBackend::cancel_token");
        TrinoCancelToken {
            client: Arc::clone(&conn.client),
            runtime: Arc::clone(&conn.runtime),
            state: Arc::new(CancelState::default()),
            liveness: conn.liveness.clone(),
        }
    }

    fn cancel(token: &TrinoCancelToken) -> Result<(), TrinoError> {
        execute::cancel(token)
    }

    /// The other half of [`Backend::cancel`]: `cancel` signals the token, this
    /// observes it, and core turns a `true` here into the `HY008` the spec
    /// gives a function interrupted by `SQLCancel`.
    ///
    /// This covers the cancel that lands *between* page requests; see
    /// `TrinoError::OperationCancelled` for the in-flight half and why both
    /// exist.
    fn is_cancelled(token: &TrinoCancelToken) -> bool {
        token.state.is_cancelled()
    }

    /// Core enforces `SQL_ATTR_QUERY_TIMEOUT` by cancelling, because Trino
    /// offers no per-statement server-side deadline this driver can set.
    ///
    /// The alternative, `SET SESSION query_max_run_time`, would work, since
    /// `trino-rust-client` tracks `X-Trino-Set-Session`, and is rejected on two
    /// counts. It is a *session* property, so every statement on the connection
    /// would get the most recently set value, where core's timer is armed per
    /// statement and matches the attribute's scope. And it would cost a round
    /// trip inside `SQLSetStmtAttr`, which applications call freely and the
    /// spec does not expect to block.
    ///
    /// [`QueryTimeout::CoreCancels`] asserts that [`Backend::cancel`] really
    /// cancels, and it does: it issues Trino's `DELETE /v1/query/{id}`, so the
    /// coordinator stops the work. That property is what normally argues for
    /// [`QueryTimeout::DataSource`]. [`Backend::is_cancelled`] is implemented
    /// alongside, as this variant requires.
    ///
    /// The deadline covers `SQLFetch`, which is what makes it useful against
    /// Trino: the coordinator answers with column metadata before it has
    /// computed a row, so `exec_direct` returns in milliseconds and a slow
    /// query spends its time paging.
    ///
    /// unixODBC's `Threading` level does not affect it, unlike a cross-thread
    /// `SQLCancel`: core's timer calls [`Backend::cancel`] directly from inside
    /// this shared object, so it never crosses the Driver Manager.
    fn set_query_timeout(
        _conn: &TrinoConnection,
        seconds: usize,
    ) -> Result<QueryTimeout, TrinoError> {
        tracing::debug!(seconds, "TrinoBackend::set_query_timeout");
        Ok(QueryTimeout::CoreCancels)
    }

    /// Answered from the flag `map_trino_error_on` sets, never from a probe.
    ///
    /// A connection pool reads this on every checkout, and the spec asks a
    /// driver to minimise what it sends to the server, so a round trip here
    /// would be paid on a path that runs far more often than a query does.
    fn connection_dead(conn: &TrinoConnection) -> bool {
        let dead = conn.liveness.is_dead();
        tracing::debug!(dead, "TrinoBackend::connection_dead");
        dead
    }

    // --- Delegations ---

    fn exec_direct(
        conn: &TrinoConnection,
        cancel: &TrinoCancelToken,
        sql: &str,
    ) -> Result<TrinoStatement, TrinoError> {
        execute::exec_direct(conn, cancel, sql)
    }

    fn prepare(
        conn: &TrinoConnection,
        cancel: &TrinoCancelToken,
        sql: &str,
    ) -> Result<TrinoStatement, TrinoError> {
        execute::prepare(conn, cancel, sql)
    }

    fn execute(
        conn: &TrinoConnection,
        cancel: &TrinoCancelToken,
        stmt: &mut TrinoStatement,
        params: &[ColumnValue],
    ) -> Result<ExecuteOutcome, TrinoError> {
        execute::execute(conn, cancel, stmt, params)
    }

    // --- Capability statements ---
    //
    // Core derives the matching `SQLGetInfo` values from these, so none of
    // them may also be answered from `info::trino_get_info`: an arm there
    // would shadow the hook for `SQLGetInfo` while the hook kept driving
    // `SQLGetConnectAttr` and the `HY024` validation in `sql_set_connect_attr`.
    //
    // Every value below was measured against a live coordinator, not read off
    // the documentation; the probe for each is named in its doc comment.

    /// Trino qualifies names as `catalog.schema.table`, and this driver's
    /// catalog functions query `information_schema` in a named catalog.
    fn supports_catalogs(_conn: &TrinoConnection) -> bool {
        true
    }

    fn supports_schemas(_conn: &TrinoConnection) -> bool {
        true
    }

    fn alter_table_support(_conn: &TrinoConnection) -> u32 {
        info::TRINO_ALTER_TABLE
    }

    fn outer_join_capabilities(_conn: &TrinoConnection) -> u32 {
        info::TRINO_OUTER_JOIN_CAPABILITIES
    }

    /// `GROUP BY` must contain every non-aggregated column in the select list,
    /// and may contain columns that are not in it: `SELECT a, b ... GROUP BY a`
    /// fails with `EXPRESSION_NOT_AGGREGATE`, while `SELECT a ... GROUP BY a, b`
    /// succeeds. That is `SQL_GB_GROUP_BY_CONTAINS_SELECT` exactly.
    fn group_by(_conn: &TrinoConnection) -> u16 {
        SQL_GB_GROUP_BY_CONTAINS_SELECT
    }

    /// Trino's default null ordering is `NULLS LAST` *regardless of the
    /// ordering direction*: `ORDER BY x` and `ORDER BY x DESC` both place NULLs
    /// last. `SQL_NC_END` is the value for that. `SQL_NC_HIGH` would mean the
    /// position follows `ASC`/`DESC`, which is a different data source.
    ///
    /// <https://trino.io/docs/current/sql/select.html>
    fn null_collation(_conn: &TrinoConnection) -> u16 {
        SQL_NC_END
    }

    /// Table correlation names are supported and unrestricted:
    /// `FROM (VALUES 1) AS x(a)` binds a name unrelated to the table's own.
    fn correlation_name(_conn: &TrinoConnection) -> u16 {
        SQL_CN_ANY
    }

    /// The connection-string keywords whose values are bearer tokens.
    ///
    /// Core keeps a substring heuristic underneath that already catches all
    /// three of this driver's secrets (`password`, and `token` for both spellings
    /// below), so declaring them redacts nothing that leaked before. It states
    /// the driver's own vocabulary explicitly instead of relying on another
    /// crate's pattern list to keep matching it, and it is what makes a
    /// `{:?}` on the `ConnectParams` handed to `connect` redact too.
    ///
    /// `Password` is core's own spec-defined keyword, redacted there by name.
    fn sensitive_connect_keywords() -> Cow<'static, [Cow<'static, str>]> {
        use types::connect_params::{
            PARAM_ACCESS_TOKEN, PARAM_EXTRA_CREDENTIALS, PARAM_EXTRA_HEADERS, PARAM_PROXY_PASSWORD,
            PARAM_TOKEN,
        };
        Cow::Borrowed(&[
            Cow::Borrowed(PARAM_PROXY_PASSWORD),
            Cow::Borrowed(PARAM_ACCESS_TOKEN),
            Cow::Borrowed(PARAM_TOKEN),
            // Whole values are credentials the connection forwards to a
            // connector: an S3 key, a Kerberos ticket. Core has no way to
            // know a `name:value` list holds secrets, so it has to be declared.
            Cow::Borrowed(PARAM_EXTRA_CREDENTIALS),
            // Not credentials by definition, unlike the three above, but a
            // header a gateway demands is routinely an API key and the name
            // alone does not say. Declared because the cost of redacting a
            // header that turns out to be innocuous is nothing, and the cost of
            // echoing one that was not is a key in a log.
            Cow::Borrowed(PARAM_EXTRA_HEADERS),
        ])
    }

    /// Trino folds unquoted identifiers to lower case and stores them that
    /// way, so `SELECT * FROM Foo` and `SELECT * FROM foo` name the same
    /// table and `SQLTables` reports it as `foo`.
    ///
    /// This is what an application reads to decide how to quote generated
    /// SQL, which is why core requires the hook rather than defaulting it:
    /// every one of the four `SQL_IC_*` values is a different claim about how
    /// the data source folds identifiers, and no default can be legal.
    ///
    /// <https://trino.io/docs/current/language/reserved.html>
    fn identifier_case(_conn: &TrinoConnection) -> u16 {
        SQL_IC_LOWER
    }

    /// `SQL_IC_LOWER` as well: a *quoted* identifier is case-insensitive too,
    /// and the system catalog stores it lower case.
    ///
    /// Not the `SQL_IC_SENSITIVE` a reader of the SQL standard would expect,
    /// and measured against a live coordinator. A column created in PostgreSQL
    /// as `"MixedCol"`, reached through the `postgresql` catalog:
    ///
    /// | Probe | Result |
    /// |---|---|
    /// | `information_schema.columns.column_name` | `mixedcol` |
    /// | `SELECT "MixedCol" FROM ...` | 1 row |
    /// | `SELECT "mixedcol" FROM ...` | 1 row |
    /// | `SELECT "MIXEDCOL" FROM ...` | 1 row |
    ///
    /// All three spellings resolve, so quoted identifiers are case-*in*sensitive,
    /// which rules out `SQL_IC_SENSITIVE`, and the catalog reports the name
    /// folded down, which rules out `SQL_IC_MIXED`. That is `SQL_IC_LOWER`'s
    /// definition exactly. The same holds one level up: `CREATE TABLE
    /// postgresql.s."MixedCase"` lands in PostgreSQL as `mixedcase`.
    ///
    /// An application generating SQL from `SQLColumns` / `SQLTables` output
    /// reads this to decide how to quote. `SQL_IC_SENSITIVE` would tell it a
    /// quoted name must match the catalog's spelling exactly, which Trino does
    /// not require.
    fn quoted_identifier_case(_conn: &TrinoConnection) -> u16 {
        SQL_IC_LOWER
    }

    /// `ALTER TABLE ... ADD COLUMN f integer NOT NULL` is accepted, so the
    /// `NOT NULL` column constraint is supported.
    fn non_nullable_columns(_conn: &TrinoConnection) -> u16 {
        SQL_NNC_NON_NULL
    }

    /// `ORDER BY lower(s)` is accepted, not just bare column references.
    fn expressions_in_order_by(_conn: &TrinoConnection) -> bool {
        true
    }

    /// Trino conforms to no SQL-92 level this info type can name.
    ///
    /// Entry level requires referential integrity in `CREATE TABLE`, and
    /// Trino's grammar rejects all four constraint forms outright: `PRIMARY
    /// KEY`, `UNIQUE`, `CHECK` and `REFERENCES` each fail with `SYNTAX_ERROR`.
    /// That one requirement rules the level out, and is the same measurement
    /// behind `SQL_INTEGRITY = "N"`. Entry level's other demand, `COMMIT` and
    /// `ROLLBACK`, *is* met, so the constraint grammar is the whole of the
    /// argument and a Trino release that accepted `PRIMARY KEY` calls for
    /// re-examining this.
    ///
    /// `0` is not one of the four `SQL_SC_*` values, the spec's list having no
    /// "conforms to nothing" entry, and it is the only honest answer when the
    /// lowest named level is not met. `SQL_SC_SQL92_ENTRY` would be the
    /// overstatement the capability hooks exist to prevent.
    ///
    /// [`Backend::group_by`] reporting `SQL_GB_GROUP_BY_CONTAINS_SELECT` is no
    /// reason to avoid entry level. `CONTAINS_SELECT` is strictly more
    /// permissive than the `EQUALS_SELECT` the spec names for an entry-level
    /// driver, and the spec directs applications to read the general level here
    /// and "use the other information types to determine variations from the
    /// stated standards compliance level".
    fn sql_conformance(_conn: &TrinoConnection) -> u32 {
        0
    }

    /// The units `{fn TIMESTAMPADD}` / `{fn TIMESTAMPDIFF}` accept, which is
    /// every unit `crate::escape_dialect::trino_interval_unit` can rewrite:
    /// the two lists are the same list, and a unit named here that the
    /// dialect declines would be a claim an application cannot use.
    ///
    /// `SQL_FN_TSI_FRAC_SECOND` is absent. ODBC defines it as
    /// billionths of a second; Trino's `date_add`/`date_diff` reject
    /// `nanosecond` and their finest unit is `millisecond`, which ODBC has no
    /// bit for. Claiming it would be a factor of a million out.
    fn timedate_add_intervals(_conn: &TrinoConnection) -> u32 {
        TRINO_TIMESTAMP_INTERVALS
    }

    fn timedate_diff_intervals(_conn: &TrinoConnection) -> u32 {
        TRINO_TIMESTAMP_INTERVALS
    }

    /// Every `SQL_SQ_*` predicate accepts a subquery, correlated ones
    /// included: each of `= (SELECT ...)`, `= ANY (SELECT ...)`,
    /// `<= ALL (SELECT ...)`, `IN (SELECT ...)` and `EXISTS (SELECT ...)`
    /// runs, as does a subquery referencing the outer query's row.
    fn subqueries(_conn: &TrinoConnection) -> u32 {
        SQL_SQ_COMPARISON
            | SQL_SQ_EXISTS
            | SQL_SQ_IN
            | SQL_SQ_QUANTIFIED
            | SQL_SQ_CORRELATED_SUBQUERIES
    }

    fn column_alias(_conn: &TrinoConnection) -> bool {
        true
    }

    /// `concat('a', NULL)` and `'a' || NULL` both evaluate to NULL, which is
    /// `SQL_CB_NULL`.
    fn concat_null_behavior(_conn: &TrinoConnection) -> u16 {
        SQL_CB_NULL
    }

    fn union_support(_conn: &TrinoConnection) -> u32 {
        SQL_U_UNION | SQL_U_UNION_ALL
    }

    /// `CAST` only. Trino has no `CONVERT` scalar function:
    /// `CONVERT('1', INTEGER)` fails to resolve.
    fn convert_functions(_conn: &TrinoConnection) -> u32 {
        SQL_FN_CVT_CAST
    }

    /// `false`: `SELECT b FROM t ORDER BY a` runs, so a column may be ordered
    /// by without being selected.
    fn order_by_columns_in_select(_conn: &TrinoConnection) -> bool {
        false
    }

    /// `false`. Trino *can* filter `information_schema` by privilege, but only
    /// when the deployment configures access control, and with the default
    /// allow-all it does not, and the driver cannot tell which it is talking
    /// to. `SQL_ACCESSIBLE_TABLES = "Y"` is a guarantee about the connected
    /// principal, so it must not be made on a maybe.
    fn accessible_tables(_conn: &TrinoConnection) -> bool {
        false
    }

    /// `false`. The guarantee is that the connected user can execute every
    /// procedure `SQLProcedures` returns; this driver's
    /// [`Backend::procedures`] returns none, because Trino publishes no
    /// metadata naming them (see AGENTS.md). Answering `"Y"` about an empty
    /// set would be vacuously true and read as a claim about a set that does
    /// not exist, so it stays `"N"`, which is what `SQL_ACCESSIBLE_PROCEDURES`
    /// reports.
    fn accessible_procedures(_conn: &TrinoConnection) -> bool {
        false
    }

    /// `false`. The Integrity Enhancement Facility is referential-integrity
    /// DDL, and Trino's grammar rejects all four constraint forms outright:
    /// `PRIMARY KEY`, `UNIQUE`, `CHECK` and `REFERENCES` each fail with
    /// `SYNTAX_ERROR` against a live coordinator. That is the same measurement
    /// [`TrinoBackend::sql_conformance`] cites for refusing SQL-92 entry level.
    fn integrity(_conn: &TrinoConnection) -> bool {
        false
    }

    /// The characters legal in an unquoted identifier beyond `a`–`z`, `A`–`Z`,
    /// `0`–`9` and `_`: none, so the empty string.
    ///
    /// A measurement rather than an understatement: `SELECT 1 AS a@b` and the
    /// same with `:`, `$`, `#`, `-` and a space each fail with `SYNTAX_ERROR`
    /// against a live coordinator, while `a_b` and `ab` succeed. Trino's
    /// `IDENTIFIER` production is `(LETTER | '_') (LETTER | DIGIT | '_')*`, and
    /// that is exactly the set ODBC excludes from this info type.
    fn special_characters(_conn: &TrinoConnection) -> Cow<'static, str> {
        Cow::Borrowed("")
    }

    /// `false`: writes reach whichever connector backs the catalog, and
    /// `CREATE TABLE`, `INSERT` and `DROP TABLE` all run against the
    /// PostgreSQL catalog in the test stack.
    fn data_source_read_only(_conn: &TrinoConnection) -> bool {
        false
    }

    /// Backslash, which is what `metadata.rs` emits: a catalog-function
    /// pattern containing a wildcard becomes `LIKE '...' ESCAPE '\'`.
    fn search_pattern_escape(_conn: &TrinoConnection) -> Cow<'static, str> {
        Cow::Borrowed("\\")
    }

    /// Trino's reserved words, raw: core subtracts ODBC's own, sorts and
    /// joins them into `SQL_KEYWORDS`. See `info::TRINO_RESERVED_KEYWORDS`
    /// for where the list comes from and why it is static rather than probed.
    fn keywords(_conn: &TrinoConnection) -> Cow<'static, [Cow<'static, str>]> {
        Cow::Borrowed(info::reserved_keywords())
    }

    /// `SQL_TC_DML`: transactions carry DML, and DDL inside one is an error.
    ///
    /// True for `postgresql` and every JDBC-backed catalog, where a
    /// `CREATE TABLE` inside a transaction is `AUTOCOMMIT_WRITE_CONFLICT`. It
    /// understates the `hive` catalog, where DDL in a transaction works, and
    /// understating is the safe direction: an application that believes this is
    /// never wrong, while one believing `SQL_TC_ALL` would be wrong on the
    /// catalog most applications use.
    ///
    /// `u16`, not `u32`: `SQL_TXN_CAPABLE` is an `SQLUSMALLINT` per the
    /// `SQLGetInfo` page, while the `SQL_TC_*` constants are typed `u32` for
    /// use in bitmask expressions.
    fn txn_capable(_conn: &TrinoConnection) -> u16 {
        SQL_TC_DML as u16
    }

    /// `true`. Each connection carries its own Trino session and therefore its
    /// own `X-Trino-Transaction-Id`, so transactions on separate connections
    /// are independent.
    ///
    /// One *session* holds at most one transaction, which is what Trino reports
    /// as `NOT_SUPPORTED: Nested transactions not supported`, and is a
    /// different question from this one.
    fn multiple_active_txn(_conn: &TrinoConnection) -> bool {
        true
    }

    /// `SQL_TXN_READ_UNCOMMITTED`, the level Trino applies to a bare
    /// `START TRANSACTION`, which is what this driver issues.
    fn default_txn_isolation(_conn: &TrinoConnection) -> u32 {
        SQL_TXN_READ_UNCOMMITTED
    }

    /// `SQL_TXN_READ_UNCOMMITTED` alone, the only level every catalog accepts.
    ///
    /// Trino's grammar takes all four, but the *connector* vets the level, and
    /// not until the first statement that touches a catalog. Measured against
    /// the test stack:
    ///
    /// | Level | tpcds | postgresql | hive |
    /// |---|---|---|---|
    /// | READ UNCOMMITTED | ok | ok | ok |
    /// | READ COMMITTED | ok | ok | `UNSUPPORTED_ISOLATION_LEVEL` |
    /// | REPEATABLE READ | ok | `UNSUPPORTED_ISOLATION_LEVEL` | same |
    /// | SERIALIZABLE | ok | `UNSUPPORTED_ISOLATION_LEVEL` | same |
    ///
    /// One connection can span catalogs that disagree, so anything wider would
    /// be a promise this driver cannot keep, and it would be broken as a
    /// failed query rather than as a refused attribute. Core's
    /// `validate_txn_isolation` rejects every other level with `HY024` before
    /// it reaches the wire.
    fn txn_isolation_options(_conn: &TrinoConnection) -> u32 {
        SQL_TXN_READ_UNCOMMITTED
    }

    /// `SQL_CB_CLOSE`. Trino discards a transaction's result sets when it ends:
    /// a page request afterwards answers `GENERAL_INTERNAL_ERROR: Already
    /// finished`.
    ///
    /// Measured against a live coordinator, with controls that rule out the
    /// alternatives: the same held cursor resumes across an unrelated statement
    /// on the same session, and across no transaction at all, delivering every
    /// remaining row. Only the transaction ending kills it.
    ///
    /// `Close` rather than `Delete` because the access plan survives; Trino has
    /// nothing that a commit unprepares.
    fn cursor_commit_behavior() -> CursorBehavior {
        CursorBehavior::Close
    }

    /// `SQL_CB_CLOSE`, for the reason given on
    /// [`TrinoBackend::cursor_commit_behavior`]: a rollback ends the
    /// transaction exactly as a commit does, and takes the result sets with it.
    fn cursor_rollback_behavior() -> CursorBehavior {
        CursorBehavior::Close
    }

    // --- Identity ---
    //
    // The two driver-level answers take no connection, because the Windows
    // Driver Manager asks for them before `SQLDriverConnectW`. Declaring both
    // is what lets core answer the whole pre-connect group the DM wants
    // (`SQL_DRIVER_NAME`, `SQL_DRIVER_VER`, `SQL_DRIVER_ODBC_VER`,
    // `SQL_ASYNC_DBC_FUNCTIONS` and `SQL_MAX_CONCURRENT_ACTIVITIES`), so
    // `get_info_pre_connect` overrides nothing for its benefit.

    /// The name the driver is registered under in `odbcinst.ini` and in the
    /// Windows registry; `packaging/` writes exactly this string.
    fn driver_name() -> Cow<'static, str> {
        Cow::Borrowed("stackable-odbc-trino")
    }

    /// This crate's `Cargo.toml` version, in the spec's `##.##.####` form.
    fn driver_version() -> Cow<'static, str> {
        Cow::Owned(stackable_odbc_core::driver_version!())
    }

    /// The DBMS is Trino whatever the connection reached: this driver speaks
    /// only Trino's REST protocol, so there is no other answer.
    fn dbms_name(_conn: &TrinoConnection) -> Cow<'static, str> {
        Cow::Borrowed("Trino")
    }

    /// The coordinator's own version, captured from the `X-Trino-Server`-style
    /// probe `connect` runs, already normalised to `##.##.####`.
    ///
    /// Connection-dependent, which is why the pre-connect path in
    /// `info::get_info_pre_connect` answers the empty string instead: before
    /// a connection exists there is no server to report a version for, and the
    /// empty string is the spec's "not available".
    fn dbms_version(conn: &TrinoConnection) -> Cow<'static, str> {
        Cow::Owned(conn.dbms_version.clone())
    }

    /// The catalog the session is on **now**, which is not necessarily the one
    /// the `Catalog` connection-string key named.
    ///
    /// This is the one place the value lives. Core feeds it to both readers the
    /// spec makes synonyms (`SQLGetConnectAttr(SQL_ATTR_CURRENT_CATALOG)` and
    /// `SQLGetInfo(SQL_DATABASE_NAME)`), so there is no arm for either in
    /// `info.rs`. `None` when neither the session nor the connection string
    /// names one, which both readers render as the empty string, the spec's
    /// "not available".
    ///
    /// Read from the client's session rather than from `ConnectParams`, because
    /// `USE postgresql.public` moves the coordinator's session catalog and says
    /// so in `X-Trino-Set-Catalog`, which the client tracks. Reporting the
    /// connection-string value after that names a catalog the session left, and
    /// unqualified names in the application's own SQL resolve against the one
    /// reported here.
    ///
    /// The snapshot takes a read lock and performs no I/O, so this stays cheap
    /// enough for a connection pool that reads the attribute on every checkout.
    /// `ConnectParams` remains the fallback for the window before the first
    /// response has been seen.
    ///
    /// [`Backend::set_current_catalog`] is *not* implemented, so an application
    /// can read this catalog and cannot change it through ODBC, only by
    /// executing `USE`. See below.
    fn current_catalog(conn: &TrinoConnection) -> Option<Cow<'static, str>> {
        conn.runtime
            .block_on(conn.client.session_snapshot())
            .catalog
            .or_else(|| conn.catalog.clone())
            .map(Cow::Owned)
    }

    // `set_current_catalog` keeps core's default, which reports `HYC00`, so
    // `SQLSetConnectAttr(SQL_ATTR_CURRENT_CATALOG)` fails instead of
    // pretending. `USE` is the only statement moving the session catalog, and
    // its grammar requires a schema (`USE postgresql` is `NOT_FOUND`, parsed as
    // a schema name), so honouring "set the catalog to X" means inventing one.
    // AGENTS.md, "Why the catalog cannot be set", carries the measurements and
    // the rejected alternatives. Revisit if `SET SESSION CATALOG`, or any
    // catalog-only form of `USE`, ever lands.

    fn get_info(
        conn: &TrinoConnection,
        info_type: stackable_odbc_core::types::InfoType,
    ) -> Result<InfoValue, TrinoError> {
        info::get_info(conn, info_type)
    }

    fn get_info_pre_connect(
        info_type: stackable_odbc_core::types::InfoType,
    ) -> Result<InfoValue, TrinoError> {
        info::get_info_pre_connect(info_type)
    }

    fn get_info_raw(
        conn: &TrinoConnection,
        info_type: u16,
    ) -> Option<Result<InfoValue, TrinoError>> {
        info::get_info_raw(conn, info_type)
    }

    fn get_functions() -> Cow<'static, [stackable_odbc_core::function_id::FunctionId]> {
        Cow::Borrowed(info::get_functions())
    }

    fn get_type_info(_conn: &TrinoConnection) -> Cow<'static, [TypeInfoRow]> {
        Cow::Borrowed(info::get_type_info())
    }

    // The six catalog functions, and the two enumerations that do I/O, take a
    // cancel token they do not record anything in, so `SQLCancel` cannot
    // interrupt them.
    //
    // Four of them (`primary_keys`, `foreign_keys`, `statistics`,
    // `special_columns`) return no rows without touching the network, so there
    // is nothing to cancel. `tables`, `columns`, `catalogs` and `schemas` do
    // query Trino, but through `query_all_rows` -> `Client::get_all`, which
    // pages to exhaustion inside the client and never surfaces the query id a
    // DELETE needs. Making them cancellable means replacing that with manual
    // paging.
    fn tables(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &TablesQuery<'_>,
    ) -> Result<Vec<TableRow>, TrinoError> {
        metadata::tables(conn, query)
    }

    /// The two `information_schema.tables.table_type` values `metadata::tables`
    /// maps to an ODBC `TABLE_TYPE`; it drops every other row, so this is the
    /// complete list of types a `SQLTables` result set can carry.
    fn table_types(_conn: &TrinoConnection) -> Vec<Cow<'static, str>> {
        metadata::table_types()
    }

    /// Required rather than defaulted because [`Self::supports_catalogs`]
    /// answers `true`: a backend that claims catalogs and leaves this alone
    /// answers `HYC00` to `SQLTables`' `SQL_ALL_CATALOGS` enumeration.
    fn catalogs(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
    ) -> Result<Vec<String>, TrinoError> {
        metadata::catalogs(conn)
    }

    /// Required for the same reason as [`Self::catalogs`], against
    /// [`Self::supports_schemas`].
    fn schemas(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
    ) -> Result<Vec<String>, TrinoError> {
        metadata::schemas(conn)
    }

    fn columns(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &ColumnsQuery<'_>,
    ) -> Result<Vec<ColumnRow>, TrinoError> {
        metadata::columns(conn, query)
    }

    fn primary_keys(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &PrimaryKeysQuery<'_>,
    ) -> Result<Vec<PrimaryKeyRow>, TrinoError> {
        metadata::primary_keys(conn, query)
    }

    fn foreign_keys(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &ForeignKeysQuery<'_>,
    ) -> Result<Vec<ForeignKeyRow>, TrinoError> {
        metadata::foreign_keys(conn, query)
    }

    fn statistics(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &StatisticsQuery<'_>,
    ) -> Result<Vec<StatisticsRow>, TrinoError> {
        metadata::statistics(conn, query)
    }

    fn special_columns(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &SpecialColumnsQuery<'_>,
    ) -> Result<Vec<SpecialColumnRow>, TrinoError> {
        metadata::special_columns(conn, query)
    }

    /// Answered from Trino's `DESCRIBE INPUT`, so a client sizing its buffers
    /// from `SQLDescribeParam` gets the type Trino inferred rather than core's
    /// generic `VARCHAR`. See `backend::describe_param` for the round trip and
    /// why it cannot go through the bound-parameter path.
    fn describe_param(
        conn: &TrinoConnection,
        sql: &str,
        parameter_number: u16,
    ) -> Result<Option<ParamDescriptor>, TrinoError> {
        describe_param::describe_param(conn, sql, parameter_number)
    }

    // The four catalog functions core defaults to an empty result set. Only
    // `table_privileges` has anything to read: Trino models table-level
    // privileges in `information_schema.table_privileges` and nothing else in
    // this group. All four are stated rather than left defaulted so the reason
    // is recorded next to the answer and the call is logged like every other
    // backend method; see `metadata` for what each one checked.
    fn table_privileges(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &TablePrivilegesQuery<'_>,
    ) -> Result<Vec<TablePrivilegeRow>, TrinoError> {
        metadata::table_privileges(conn, query)
    }

    fn column_privileges(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &ColumnPrivilegesQuery<'_>,
    ) -> Result<Vec<ColumnPrivilegeRow>, TrinoError> {
        metadata::column_privileges(conn, query)
    }

    fn procedures(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &ProceduresQuery<'_>,
    ) -> Result<Vec<ProcedureRow>, TrinoError> {
        metadata::procedures(conn, query)
    }

    fn procedure_columns(
        conn: &TrinoConnection,
        _cancel: &TrinoCancelToken,
        query: &ProcedureColumnsQuery<'_>,
    ) -> Result<Vec<ProcedureColumnRow>, TrinoError> {
        metadata::procedure_columns(conn, query)
    }

    /// Trino's `{fn}`/`{d}`/`{t}`/`{ts}` escape-translation dialect. See
    /// `crate::escape_dialect` for the remap table and its justification
    /// against the `SQL_*_FUNCTIONS` bitmaps in `backend/info.rs`.
    fn escape_dialect(_conn: &TrinoConnection) -> stackable_odbc_core::escape::EscapeDialect {
        crate::escape_dialect::dialect()
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    /// Not requesting external authentication, and being allowed to prompt,
    /// is the shape of every case but the OAuth 2.0 ones.
    fn without_external(
        secure: bool,
        password: Option<&str>,
        access_token: Option<&str>,
    ) -> Result<AuthChoice, TrinoError> {
        resolve_auth(secure, password, access_token, false, true)
    }

    #[test]
    fn jwt_over_https_selected() {
        assert_eq!(
            without_external(true, None, Some("tok")).unwrap(),
            AuthChoice::Jwt
        );
    }

    #[test]
    fn jwt_over_http_rejected() {
        let e = without_external(false, None, Some("tok")).unwrap_err();
        assert!(matches!(e, TrinoError::AuthConfig { .. }), "got {e:?}");
    }

    #[test]
    fn token_and_password_rejected() {
        let e = without_external(true, Some("pw"), Some("tok")).unwrap_err();
        assert!(matches!(e, TrinoError::AuthConfig { .. }), "got {e:?}");
    }

    #[test]
    fn basic_over_https_when_password_only() {
        assert_eq!(
            without_external(true, Some("pw"), None).unwrap(),
            AuthChoice::Basic
        );
    }

    #[test]
    fn basic_over_https_when_no_credentials_preserves_prior_behavior() {
        assert_eq!(
            without_external(true, None, None).unwrap(),
            AuthChoice::Basic
        );
    }

    #[test]
    fn external_over_https_selected() {
        assert_eq!(
            resolve_auth(true, None, None, true, true).unwrap(),
            AuthChoice::External
        );
    }

    #[test]
    fn external_over_http_rejected() {
        let e = resolve_auth(false, None, None, true, true).unwrap_err();
        assert!(matches!(e, TrinoError::AuthConfig { .. }), "got {e:?}");
    }

    /// The application passed `SQL_DRIVER_NOPROMPT`, so there is no way to show
    /// a login URL and no non-interactive credential to fall back to.
    #[test]
    fn external_without_a_prompter_rejected() {
        let e = resolve_auth(true, None, None, true, false).unwrap_err();
        assert!(
            matches!(&e, TrinoError::AuthConfig { message } if message.contains("SQL_DRIVER_NOPROMPT")),
            "got {e:?}"
        );
    }

    #[test]
    fn external_with_a_password_or_token_rejected() {
        for (password, token) in [(Some("pw"), None), (None, Some("tok"))] {
            let e = resolve_auth(true, password, token, true, true).unwrap_err();
            assert!(
                matches!(e, TrinoError::AuthConfig { .. }),
                "expected ambiguous-authentication for {password:?}/{token:?}, got {e:?}"
            );
        }
    }

    /// A prompter being available changes nothing when nobody asked for the
    /// interactive flow.
    #[test]
    fn a_prompter_alone_does_not_select_external() {
        assert_eq!(
            resolve_auth(true, Some("pw"), None, false, true).unwrap(),
            AuthChoice::Basic
        );
    }

    #[test]
    fn no_auth_when_neither() {
        assert_eq!(
            without_external(false, None, None).unwrap(),
            AuthChoice::None
        );
        // password over http is dropped upstream in connect(), not here:
        assert_eq!(
            without_external(false, Some("pw"), None).unwrap(),
            AuthChoice::None
        );
    }
}

#[cfg(test)]
mod tests {
    use serial_test::serial;
    use stackable_odbc_core::{
        backend::StatementBackend,
        types::{ColumnValue, FetchResult, InfoType},
    };

    use super::*;

    /// Host, port, credentials and TLS for the tests that need a live
    /// coordinator.
    ///
    /// `./integration-tests/setup.sh` serves HTTPS only, so these verify
    /// against the test CA. The path is resolved from `CARGO_MANIFEST_DIR` at
    /// compile time rather than written out: `generated/` is produced per
    /// checkout, so a literal path would only work in one of them.
    ///
    /// The credentials are part of the constant because the stack requires
    /// PASSWORD authentication on every request. `admin` is the only principal
    /// in the generated `password.db`.
    ///
    /// The parse-only tests below do *not* use this: their port and protocol
    /// are incidental to what they assert.
    const LIVE: &str = concat!(
        "Host=localhost;Port=8443;Protocol=https;User=admin;Password=admin;Certificate=",
        env!("CARGO_MANIFEST_DIR"),
        "/integration-tests/generated/certs/ca.crt"
    );

    /// A reqwest error whose `is_connect()` is set, which is what
    /// [`map_trino_error`] turns into `08S01`.
    ///
    /// Built by asking the client to reach a port nothing listens on rather
    /// than by constructing a `reqwest::Error`, which has no public
    /// constructor. Port 1 on the loopback interface is refused immediately, so
    /// this costs no wall time and reaches no network.
    fn connect_failure() -> trino_rust_client::error::Error {
        let client = ClientBuilder::new("test", "127.0.0.1")
            .port(1)
            .build()
            .expect("ClientBuilder::build performs no I/O");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Runtime::build performs no I/O");
        runtime
            .block_on(client.get_all::<trino_rust_client::Row>("SELECT 1".to_string()))
            .expect_err("nothing listens on 127.0.0.1:1")
    }

    /// A reqwest error whose `is_timeout()` is set, which is what
    /// [`map_trino_error`] turns into `HYT00`.
    ///
    /// Built against a listener on the loopback interface that accepts the
    /// connection and then answers nothing, so the request is still in flight
    /// when the client's own timeout fires. A refused port would produce a
    /// connect error instead, and no coordinator is needed to make a request
    /// take longer than it is allowed to.
    ///
    /// The port is fixed rather than OS-assigned (`:0`): a sandbox that allows
    /// loopback ports one by one, as Landlock does, can list a fixed port, but
    /// not the random one this test would then connect to. It sits below
    /// Linux's ephemeral range (32768 and up), so an outgoing connection does
    /// not take it by chance. Only this helper binds it.
    fn timeout_failure() -> trino_rust_client::error::Error {
        const PORT: u16 = 29871;
        let listener = std::net::TcpListener::bind(("127.0.0.1", PORT)).unwrap_or_else(|e| {
            panic!(
                "this test listens on 127.0.0.1:{PORT}, a fixed port so a sandbox can allow it; \
                 binding it failed (in use, or not allowed by the sandbox): {e}"
            )
        });
        let port = PORT;
        // Holds the accepted connection open, which is what makes the request
        // time out rather than fail. Detached, and outlived by the test.
        std::thread::spawn(move || {
            let _accepted = listener.accept();
            std::thread::sleep(Duration::from_secs(5));
        });

        let client = ClientBuilder::new("test", "127.0.0.1")
            .port(port)
            .client_request_timeout(Duration::from_millis(250))
            .build()
            .expect("ClientBuilder::build performs no I/O");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Runtime::build performs no I/O");
        runtime
            .block_on(client.get_all::<trino_rust_client::Row>("SELECT 1".to_string()))
            .expect_err("a listener that answers nothing cannot satisfy the request")
    }

    /// The sibling of `a_link_failure_names_the_cause_beneath_reqwest`, for the
    /// arm that classifies a timeout. reqwest hides the same detail here, and a
    /// timeout waiting for a connection is a different operational problem from
    /// one waiting for a coordinator that accepted the request and is still
    /// thinking about it.
    #[test]
    fn a_timeout_names_the_cause_beneath_reqwest() {
        let mapped = map_trino_error(timeout_failure());
        let TrinoError::QueryTimeout { message } = mapped else {
            panic!("a request that outran its timeout is HYT00, not {mapped:?}");
        };
        assert!(
            message.contains("timed out") && message.len() > "request timed out: ".len(),
            "the message must name what timed out beneath reqwest, got: {message}"
        );
    }

    /// `SQL_ATTR_CONNECTION_DEAD` asserts the connection *has been lost*, so a
    /// connection that has observed nothing must answer `SQL_CD_FALSE`. The
    /// asymmetry is the point: `false` means "not known to be dead", and a pool
    /// that reads `true` here discards the connection.
    #[test]
    fn connection_dead_is_false_until_the_link_is_observed_to_fail() {
        let conn = disconnected_trino_conn();
        assert!(
            !TrinoBackend::connection_dead(&conn),
            "a connection that has attempted nothing has not been lost"
        );
    }

    /// The flag is set from wherever the failure was seen, including a
    /// statement's page fetch, because `SQL_ATTR_CONNECTION_DEAD` is a fact
    /// about the connection, not about the handle that noticed.
    #[test]
    fn connection_dead_is_true_once_a_link_failure_is_mapped() {
        let conn = disconnected_trino_conn();
        let mapped = map_trino_error_on(&conn.liveness, connect_failure());

        assert!(
            matches!(mapped, TrinoError::CommunicationLinkFailure { .. }),
            "an unreachable coordinator is a link failure, not {mapped:?}"
        );
        assert!(
            TrinoBackend::connection_dead(&conn),
            "a mapped link failure must be visible through SQL_ATTR_CONNECTION_DEAD"
        );
    }

    /// A refused port, a certificate the client will not trust and a host that
    /// does not resolve all satisfy `is_connect()`, so one arm classifies all
    /// three and the message is the only thing separating them.
    ///
    /// `reqwest::Error`'s own `Display` separates nothing: it reports
    /// `error sending request for url (...)` for every one of them and leaves
    /// the discriminating text in `source()`. An application holding nothing
    /// but the diagnostic record, which is every Power BI user, then cannot
    /// tell a rejected certificate from a coordinator that is switched off.
    #[test]
    fn a_link_failure_names_the_cause_beneath_reqwest() {
        let mapped = map_trino_error(connect_failure());
        let TrinoError::CommunicationLinkFailure { message } = mapped else {
            panic!("an unreachable coordinator is a link failure, not {mapped:?}");
        };
        assert!(
            message.contains("refused"),
            "the message must name what failed beneath reqwest, got: {message}"
        );
    }

    /// One error wrapping another, for asserting the shape of the flattening
    /// without depending on any library's wording.
    #[derive(Debug)]
    struct Layer {
        text: String,
        source: Option<Box<Layer>>,
    }

    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.text)
        }
    }

    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.source
                .as_ref()
                .map(|s| s.as_ref() as &(dyn std::error::Error + 'static))
        }
    }

    /// Builds a chain from outermost to innermost.
    fn layers(texts: &[&str]) -> Layer {
        let mut chain: Option<Box<Layer>> = None;
        for text in texts.iter().rev() {
            chain = Some(Box::new(Layer {
                text: (*text).to_owned(),
                source: chain,
            }));
        }
        *chain.expect("layers() is only called with a non-empty slice")
    }

    /// The rejection an untrusted certificate produces is worded by rustls, not
    /// here, so what this side must guarantee is that every layer reaches the
    /// message however deep it sits. Asserted on a synthetic chain for exactly
    /// that reason: it holds whatever rustls decides to say.
    #[test]
    fn flatten_causes_reaches_every_layer() {
        let chain = layers(&[
            "error sending request for url (https://trino:8443/v1/statement)",
            "client error (Connect)",
            "invalid peer certificate: UnknownIssuer",
        ]);

        assert_eq!(
            flatten_causes(&chain),
            "error sending request for url (https://trino:8443/v1/statement): \
             client error (Connect): invalid peer certificate: UnknownIssuer"
        );
    }

    /// reqwest's layers quote the text of the layer beneath them, so a naive
    /// walk prints the same sentence several times and buries the one line that
    /// matters. A cause already present is dropped.
    #[test]
    fn flatten_causes_drops_a_cause_the_message_already_carries() {
        let chain = layers(&["outer: inner detail", "inner detail"]);

        assert_eq!(flatten_causes(&chain), "outer: inner detail");
    }

    /// Only a link failure counts. A server-side query rejection leaves the
    /// connection perfectly usable, and reporting `SQL_CD_TRUE` for one would
    /// make a pool discard a healthy connection on every application error.
    #[test]
    fn connection_dead_ignores_failures_that_leave_the_link_intact() {
        let conn = disconnected_trino_conn();
        conn.liveness.note(&TrinoError::Query {
            source: QueryCause::Server {
                error_name: "SYNTAX_ERROR".into(),
                message: "line 1:1: mismatched input".into(),
            },
            native_error: 1,
        });
        conn.liveness.note(&TrinoError::AuthFailure {
            message: "HTTP 401".into(),
        });
        conn.liveness.note(&TrinoError::QueryTimeout {
            message: "request timed out".into(),
        });

        assert!(
            !TrinoBackend::connection_dead(&conn),
            "a query error, an auth rejection and a timeout all leave the link up"
        );
    }

    /// `cancel` signals the token and `is_cancelled` observes it; core turns
    /// the latter into `HY008`. A token that has not been cancelled must not
    /// claim it was, or every unrelated failure on the statement would be
    /// reported as an application-requested cancellation.
    #[test]
    fn is_cancelled_tracks_the_token_core_passes_back() {
        let conn = disconnected_trino_conn();
        let token = TrinoBackend::cancel_token(&conn);

        assert!(
            !TrinoBackend::is_cancelled(&token),
            "a fresh token has not been cancelled"
        );

        token
            .state
            .begin_query("20260729_000000_00000_abcde".into());
        assert!(
            !TrinoBackend::is_cancelled(&token),
            "submitting a query does not cancel it"
        );

        // What `execute::cancel` publishes once its DELETE has succeeded.
        token.state.cancelled.store(true, Ordering::SeqCst);
        assert!(
            TrinoBackend::is_cancelled(&token),
            "a server-side cancel must be observable through the token"
        );
    }

    /// Core arms its timer only for `CoreCancels`, so this is what decides
    /// whether `SQL_ATTR_QUERY_TIMEOUT` is honoured at all. Returning it
    /// asserts that `cancel` really cancels; see the method's own doc.
    #[test]
    fn query_timeout_is_enforced_by_core_cancelling() {
        let conn = disconnected_trino_conn();
        assert_eq!(
            TrinoBackend::set_query_timeout(&conn, 30)
                .expect("this driver accepts a query timeout"),
            QueryTimeout::CoreCancels,
        );
    }

    /// `SQL_ATTR_CONNECTION_TIMEOUT` bounds every request on the connection, so
    /// it overrides the `QueryTimeout` key; `Some(0)` is the spec's "there is
    /// no timeout" and must not be confused with unset.
    #[test]
    fn connection_timeout_attribute_wins_over_the_connection_string_key() {
        let from_key = Duration::from_secs(30);

        assert_eq!(
            request_timeout(None, from_key),
            from_key,
            "an application that set nothing keeps the connection-string default"
        );
        assert_eq!(
            request_timeout(Some(5), from_key),
            Duration::from_secs(5),
            "an attribute the application set is the more specific instruction"
        );
        assert_eq!(
            request_timeout(Some(0), from_key),
            NO_TIMEOUT,
            "0 is 'no timeout', not 'unset': reimposing the key's 30s would \
             cap a connection that asked for none"
        );
    }

    /// The attribute and the key set the same thing, so `0` cannot mean
    /// opposite things on the two paths. `SQL_ATTR_CONNECTION_TIMEOUT = 0` is
    /// the spec's "there is no timeout"; `QueryTimeout=0` reaching reqwest as a
    /// zero duration is a request that expires before it is sent, which fails
    /// every query on the connection and is not something an operator can have
    /// meant by "no timeout".
    #[test]
    fn a_zero_query_timeout_key_means_the_same_as_a_zero_attribute() {
        assert_eq!(
            request_timeout(None, Duration::ZERO),
            NO_TIMEOUT,
            "QueryTimeout=0 must mean what SQL_ATTR_CONNECTION_TIMEOUT=0 means"
        );
    }

    /// `SQL_ATTR_LOGIN_TIMEOUT` of `0` is "the timeout is disabled and a
    /// connection attempt will wait indefinitely", which is the same behaviour
    /// as setting none.
    #[test]
    fn login_timeout_of_zero_means_wait_indefinitely() {
        assert_eq!(login_deadline(None), None);
        assert_eq!(login_deadline(Some(0)), None);
        assert_eq!(login_deadline(Some(15)), Some(Duration::from_secs(15)));
    }

    /// `SQL_USER_NAME` is "the name used in a particular database, which can be
    /// different from the login name", so what the session itself reports wins
    /// over anything the connection string said. Under
    /// `ExternalAuthentication` there is no `User` at all and the identity
    /// provider's mapping is the only source; under `SessionUser` the two
    /// differ outright.
    #[test]
    fn user_name_prefers_what_the_session_reports() {
        assert_eq!(
            session_user_name(Some("mapped_by_the_idp"), Some("run_as"), Some("login")),
            "mapped_by_the_idp"
        );
    }

    /// The probe is allowed to fail without failing the connection, so the
    /// fallbacks have to be ordered. `SessionUser` is what statements would
    /// have run as, which is what this info type asks for; `User` merely
    /// authenticated.
    #[test]
    fn user_name_falls_back_to_session_user_before_the_login_name() {
        assert_eq!(
            session_user_name(None, Some("run_as"), Some("login")),
            "run_as"
        );
        assert_eq!(session_user_name(None, None, Some("login")), "login");
    }

    /// `ExternalAuthentication` requires no `User`, so a failed probe can leave
    /// nothing to report. The empty string is the spec's "not available" for a
    /// string info type, the same answer `SQL_DBMS_VER` gives for a failed
    /// version probe.
    #[test]
    fn user_name_is_empty_when_nothing_can_name_the_user() {
        assert_eq!(session_user_name(None, None, None), "");
    }

    fn zone(name: &str) -> SessionZone {
        SessionZone::parse(name).expect("a zone Trino reports")
    }

    /// `SET TIME ZONE` changes the session after connect, and Trino reports it
    /// as the `time_zone_id` session property, so it wins over both
    /// connect-time sources.
    #[test]
    fn a_set_time_zone_wins_over_the_connection_string_and_the_server() {
        assert_eq!(
            effective_session_zone(Some("+05:30"), Some(zone("Europe/Berlin")), zone("UTC")),
            zone("+05:30")
        );
    }

    /// `TimeZone=` is sent as `X-Trino-Time-Zone`, so it is the session's zone
    /// until a `SET TIME ZONE`; the server default applies only without it.
    #[test]
    fn the_connection_string_zone_wins_over_the_server_default() {
        assert_eq!(
            effective_session_zone(None, Some(zone("Europe/Berlin")), zone("UTC")),
            zone("Europe/Berlin")
        );
        assert_eq!(
            effective_session_zone(None, None, zone("America/New_York")),
            zone("America/New_York")
        );
    }

    /// A `time_zone_id` this driver cannot read is not a reason to fail a
    /// fetch: the next source is used, and the mismatch is logged.
    #[test]
    fn an_unreadable_time_zone_id_falls_back() {
        assert_eq!(
            effective_session_zone(Some("Mars/Olympus"), None, zone("UTC")),
            zone("UTC")
        );
    }

    #[test]
    fn get_type_info_returns_all_trino_types() {
        let conn = disconnected_trino_conn();
        let types = TrinoBackend::get_type_info(&conn);
        assert!(!types.is_empty(), "should return at least one type");

        let names: Vec<&str> = types.iter().map(|t| t.type_name()).collect();
        for expected in &[
            "BOOLEAN",
            "TINYINT",
            "SMALLINT",
            "INTEGER",
            "BIGINT",
            "REAL",
            "DOUBLE",
            "DECIMAL",
            "VARCHAR",
            "CHAR",
            "VARBINARY",
            "DATE",
            "TIME",
            "TIMESTAMP",
            "JSON",
            "UUID",
        ] {
            assert!(names.contains(expected), "missing type: {expected}");
        }

        // Datetime types must have sql_data_type=9 (SQL_DATETIME) and a sub-type code
        let date = types.iter().find(|t| t.type_name() == "DATE").unwrap();
        assert_eq!(date.sql_data_type(), 9);
        assert_eq!(date.sql_datetime_sub(), Some(1));

        let time = types.iter().find(|t| t.type_name() == "TIME").unwrap();
        assert_eq!(time.sql_data_type(), 9);
        assert_eq!(time.sql_datetime_sub(), Some(2));

        let ts = types.iter().find(|t| t.type_name() == "TIMESTAMP").unwrap();
        assert_eq!(ts.sql_data_type(), 9);
        assert_eq!(ts.sql_datetime_sub(), Some(3));

        // Integer types must have num_prec_radix=10 and unsigned=false
        let bigint = types.iter().find(|t| t.type_name() == "BIGINT").unwrap();
        assert_eq!(bigint.num_prec_radix(), Some(10));
        assert_eq!(bigint.unsigned(), Some(false));
    }

    // -----------------------------------------------------------------------
    // ODBC special catalog enumeration mode tests
    // -----------------------------------------------------------------------

    /// The `SQL_ALL_TABLE_TYPES` enumeration is a static declaration and needs
    /// no Trino connection. Core turns these into the result set (every
    /// column but `TABLE_TYPE` NULL), so this pins the values, not the shape.
    ///
    /// Upper case is spec-mandated: applications specify table types in upper
    /// case and the driver maps them to whatever the data source needs.
    #[test]
    fn table_types_are_table_and_view_in_upper_case() {
        assert_eq!(metadata::table_types(), vec!["TABLE", "VIEW"]);
    }

    /// The `LIKE ''` filter must return nothing even for a catalog with many
    /// schemas: the probe proves the catalog resolves, it is not a listing.
    #[test]
    #[ignore = "requires Trino at localhost:8443; run with: cargo test -- --ignored backend"]
    fn validation_query_returns_no_rows_for_a_populated_catalog() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        let rows = query_all_rows(&conn, validation_query(Some("tpcds"))).unwrap();
        assert!(rows.is_empty(), "probe returned {} rows", rows.len());
    }

    /// The validation query resolves the session catalog, so a catalog that
    /// does not exist is caught at connect rather than at the first query.
    #[test]
    #[ignore = "requires Trino at localhost:8443; run with: cargo test -- --ignored backend"]
    fn connect_with_unknown_catalog_fails_with_08001() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};

        let params = ConnectParams::parse(&format!("{LIVE};Catalog=no_such_catalog")).unwrap();
        let Err(err) = TrinoBackend::connect(&params) else {
            panic!("connect with an unknown catalog must fail");
        };
        assert_eq!(
            OdbcError::from(err).sqlstate().as_str(),
            sql_state::CLIENT_UNABLE_TO_ESTABLISH_CONNECTION
        );
    }

    /// A successful connect runs a validation query, so this needs a live Trino.
    #[test]
    #[ignore = "requires Trino at localhost:8443; run with: cargo test -- --ignored backend"]
    fn connect_creates_runtime() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let mut conn = TrinoBackend::connect(&params).unwrap();
        TrinoBackend::disconnect(&mut conn).unwrap();
    }

    #[test]
    fn connect_missing_host_returns_error() {
        let params = ConnectParams::parse("Port=8080;User=admin;Password=admin").unwrap();
        assert!(TrinoBackend::connect(&params).is_err());
    }

    #[test]
    fn connect_invalid_port_returns_error() {
        let params = ConnectParams::parse("Host=localhost;Port=notanumber;User=admin").unwrap();
        assert!(TrinoBackend::connect(&params).is_err());
    }

    // These assert on the parsed parameters rather than calling `connect`,
    // which cannot succeed without a live Trino: it runs a validation query.
    // What they cover is the parsing.

    #[test]
    fn connect_custom_query_timeout_accepted() {
        let params = ConnectParams::parse(
            "Host=localhost;Port=8080;Protocol=http;User=test;QueryTimeout=60",
        )
        .unwrap();
        let p = types::connect_params::TrinoConnectParams::try_from(&params).unwrap();
        assert_eq!(p.query_timeout().as_secs(), 60);
    }

    #[test]
    fn connect_login_timeout_alias_accepted() {
        let params = ConnectParams::parse(
            "Host=localhost;Port=8080;Protocol=http;User=test;LoginTimeout=10",
        )
        .unwrap();
        let p = types::connect_params::TrinoConnectParams::try_from(&params).unwrap();
        assert_eq!(p.query_timeout().as_secs(), 10);
    }

    /// Refused, not defaulted. The old behaviour logged a `warn!` and used 30s,
    /// which no application can see, so a mistyped timeout looked applied and
    /// was not. `MaxAttempts` and `ExternalAuthenticationTimeout` both refuse,
    /// and the argument is the same for all three.
    #[test]
    fn connect_rejects_an_unparseable_query_timeout() {
        for (key, value) in [
            ("QueryTimeout", "soon"),
            ("QueryTimeout", "-1"),
            ("QueryTimeout", "30s"),
            ("LoginTimeout", "later"),
        ] {
            let params = ConnectParams::parse(&format!(
                "Host=localhost;Port=8080;Protocol=http;User=test;{key}={value}"
            ))
            .unwrap();
            let Err(err) = types::connect_params::TrinoConnectParams::try_from(&params) else {
                panic!("{key}={value} must be refused");
            };
            let message = err.to_string();
            assert!(
                message.contains(&key.to_lowercase()) && message.contains(value),
                "the error must name the key and the offending value: {message}"
            );
        }
    }

    /// `0` is the spec's "no timeout" rather than a mistake, and
    /// `request_timeout` turns it into `NO_TIMEOUT`. It must not be swept up by
    /// the rejection above.
    #[test]
    fn connect_accepts_a_zero_query_timeout() {
        let params =
            ConnectParams::parse("Host=localhost;Port=8080;Protocol=http;User=test;QueryTimeout=0")
                .unwrap();
        let p = types::connect_params::TrinoConnectParams::try_from(&params).unwrap();
        assert_eq!(p.query_timeout(), Duration::ZERO);
        assert_eq!(request_timeout(None, p.query_timeout()), NO_TIMEOUT);
    }

    /// A DSN editor that writes every keyword it knows leaves an untouched
    /// field blank. Blank is unset, not invalid: refusing it would break data
    /// sources this driver did not write, for a value nobody chose.
    #[test]
    fn connect_treats_a_blank_query_timeout_as_unset() {
        for pair in ["QueryTimeout=", "LoginTimeout=", "QueryTimeout=   "] {
            let params = ConnectParams::parse(&format!(
                "Host=localhost;Port=8080;Protocol=http;User=test;{pair}"
            ))
            .unwrap();
            let p = types::connect_params::TrinoConnectParams::try_from(&params)
                .unwrap_or_else(|e| panic!("{pair:?} must parse: {e}"));
            assert_eq!(p.query_timeout().as_secs(), 30, "for {pair:?}");
        }
    }

    #[test]
    fn validation_query_without_catalog_is_catalog_free() {
        assert_eq!(validation_query(None), "SELECT 1");
    }

    #[test]
    fn validation_query_with_catalog_resolves_it() {
        assert_eq!(
            validation_query(Some("tpcds")),
            r#"SHOW SCHEMAS FROM "tpcds" LIKE ''"#
        );
    }

    #[test]
    fn validation_query_escapes_quotes_in_catalog_name() {
        assert_eq!(
            validation_query(Some(r#"we"ird"#)),
            r#"SHOW SCHEMAS FROM "we""ird" LIKE ''"#
        );
    }

    /// The session's catalog outranks the connection string's, which is what
    /// makes `SQL_ATTR_CURRENT_CATALOG` follow a `USE`. Asserted offline: the
    /// snapshot is client-side state, so a client built with a catalog reports
    /// it with no coordinator in the loop, exactly as one that learnt it from
    /// `X-Trino-Set-Catalog` would.
    #[test]
    fn current_catalog_prefers_the_session_over_the_connection_string() {
        let client = ClientBuilder::new("test", "localhost")
            .port(8080)
            .catalog("moved_to")
            .build()
            .expect("ClientBuilder::build performs no I/O and cannot fail here");
        let conn = TrinoConnection {
            client: Arc::new(client),
            ..disconnected_trino_conn_with_catalog(Some("connected_with"))
        };

        assert_eq!(
            TrinoBackend::current_catalog(&conn).as_deref(),
            Some("moved_to")
        );
    }

    /// `USE` moves the session catalog, and the reported one moves with it.
    ///
    /// Takes its own connection rather than [`shared_trino_conn`]: `USE`
    /// changes session state for every later statement on that connection, so
    /// running it on the shared one would leak a different catalog into
    /// whichever test ran next.
    ///
    /// Measured against the live stack, this is the whole point of reading the
    /// session: before the switch `SQL_DATABASE_NAME` is `tpcds`, after it
    /// `postgresql`, and `SELECT count(*) FROM customers`, unqualified,
    /// resolves in `postgresql.public`. Reporting `tpcds` there would name a
    /// catalog the session had left, while the application's own unqualified
    /// names resolved somewhere else.
    #[test]
    #[serial(backend)]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn backend_current_catalog_follows_a_use_statement() {
        let params = ConnectParams::parse(&format!("{LIVE};Catalog=tpcds")).expect("parse params");
        let conn = TrinoBackend::connect(&params).expect("connect");

        assert_eq!(
            TrinoBackend::current_catalog(&conn).as_deref(),
            Some("tpcds"),
            "the connection string's catalog is reported before any USE"
        );

        let cancel = TrinoBackend::cancel_token(&conn);
        TrinoBackend::exec_direct(&conn, &cancel, "USE postgresql.public").expect("USE");

        assert_eq!(
            TrinoBackend::current_catalog(&conn).as_deref(),
            Some("postgresql"),
            "USE moved the session catalog, so the reported one has to move too"
        );
    }

    /// `SQL_USER_NAME` is answered from the coordinator, not from the
    /// connection string: `SessionUser` and an `ExternalAuthentication` login
    /// both make the effective user differ from the one that authenticated,
    /// and `current_user` is the only thing that knows which.
    ///
    /// `SQL_SERVER_NAME` and `SQL_DATA_SOURCE_NAME` ride along because all
    /// three are settled by the same connect, and `LIVE` is a DSN-less
    /// connection string, which is the one case the spec does define the empty
    /// string for.
    #[test]
    #[serial(backend)]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn backend_identity_strings_come_from_the_connection() {
        let params = ConnectParams::parse(LIVE).expect("parse params");
        let conn = TrinoBackend::connect(&params).expect("connect");

        for (info_type, expected) in [
            (InfoType::UserName, "admin"),
            (InfoType::ServerName, "localhost"),
            (InfoType::DataSourceName, ""),
        ] {
            assert_eq!(
                TrinoBackend::get_info(&conn, info_type).expect("get_info"),
                InfoValue::String(expected.to_string()),
                "{info_type:?}"
            );
        }
    }

    /// The `Catalog` connection-string value is still reported while the
    /// session names none, which is the window before the first response has
    /// been seen.
    #[test]
    fn current_catalog_falls_back_to_the_connection_string() {
        let conn = disconnected_trino_conn_with_catalog(Some("from_the_dsn"));
        assert_eq!(
            TrinoBackend::current_catalog(&conn).as_deref(),
            Some("from_the_dsn")
        );
    }

    /// Neither source names one, which both readers render as the empty string.
    #[test]
    fn current_catalog_is_none_when_nothing_names_one() {
        let conn = disconnected_trino_conn();
        assert_eq!(TrinoBackend::current_catalog(&conn), None);
    }

    #[test]
    fn error_mapping_connection_failed_produces_08001() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};
        let err = connection_failed(TrinoError::CommunicationLinkFailure {
            message: "connection refused".into(),
        });
        let odbc_err: OdbcError = err.into();
        assert_eq!(
            odbc_err.sqlstate().as_str(),
            sql_state::CLIENT_UNABLE_TO_ESTABLISH_CONNECTION
        );
    }

    /// An unreachable coordinator must be reported by `connect` itself, not
    /// deferred to the application's first query.
    #[test]
    fn connect_to_unreachable_server_fails_with_08001() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};

        // Port 1 is reserved and never listening; the client does not retry
        // connection-refused, so this fails fast.
        let params = ConnectParams::parse("Host=127.0.0.1;Port=1;User=test").unwrap();
        let Err(err) = TrinoBackend::connect(&params) else {
            panic!("connect to an unreachable server must fail");
        };
        assert_eq!(
            OdbcError::from(err).sqlstate().as_str(),
            sql_state::CLIENT_UNABLE_TO_ESTABLISH_CONNECTION
        );
    }

    /// A declaration naming a keyword this driver never reads is a silent
    /// no-op, so it is asserted against the constants the parser uses rather
    /// than against string literals repeated here.
    ///
    /// `Password` is absent for a reason: it is core's own spec-defined
    /// keyword, redacted there by name rather than by this hook.
    #[test]
    fn every_trino_specific_secret_keyword_is_declared_sensitive() {
        use types::connect_params::{
            PARAM_ACCESS_TOKEN, PARAM_EXTRA_CREDENTIALS, PARAM_EXTRA_HEADERS, PARAM_TOKEN,
        };

        let declared = TrinoBackend::sensitive_connect_keywords();
        for key in [
            PARAM_ACCESS_TOKEN,
            PARAM_TOKEN,
            PARAM_EXTRA_CREDENTIALS,
            PARAM_EXTRA_HEADERS,
        ] {
            assert!(
                declared.iter().any(|d| d == key),
                "{key} can carry a credential but is not declared sensitive; declared: {declared:?}"
            );
        }
    }

    /// Builds a Trino server-side query error with the given code and name.
    fn query_error(error_code: i32, error_name: &str) -> trino_rust_client::models::QueryError {
        trino_rust_client::models::QueryError {
            message: "line 1:8: mismatched input 'FROM'".into(),
            sql_state: None,
            error_code,
            error_name: error_name.into(),
            error_type: "USER_ERROR".into(),
            error_location: None,
            failure_info: None,
        }
    }

    /// `SQLGetDiagRec` reports the native error through `NativeErrorPtr`, and
    /// Trino's own error taxonomy is the only thing that can meaningfully go
    /// there. Zero for every failure tells an application nothing.
    #[test]
    fn a_query_error_carries_trinos_own_code_as_the_native_error() {
        use stackable_odbc_core::errors::OdbcError;

        // SYNTAX_ERROR is Trino error code 1.
        let odbc_err = OdbcError::from(map_trino_error(query_error(1, "SYNTAX_ERROR").into()));

        assert_eq!(odbc_err.native_error(), 1);
    }

    /// The diagnostic message is built from the whole causal chain, so the
    /// client error has to stay attached rather than being flattened into a
    /// string at the point of mapping.
    #[test]
    fn a_query_error_keeps_the_client_error_as_its_cause() {
        use stackable_odbc_core::errors::OdbcError;

        let odbc_err = OdbcError::from(map_trino_error(query_error(1, "SYNTAX_ERROR").into()));

        let cause = odbc_err.cause().expect("the client error must be retained");
        assert!(
            cause.to_string().contains("SYNTAX_ERROR"),
            "the cause must name the Trino error, got: {cause}"
        );
    }

    /// `SQLGetData`'s and `SQLDescribeCol`'s `07009` rows both carry the clause
    /// "the value specified for the argument *ColumnNumber* was greater than
    /// the number of columns in the result set" with no `(DM)` marker, so it is
    /// the driver's to return. `HY000` says only "something went wrong", where
    /// an application walking columns until it runs out reads `07009` as the
    /// end of the descriptor list.
    ///
    /// Column 0 already answers `07009` from core, which refuses the bookmark
    /// binding before it reaches a backend.
    #[test]
    fn a_column_past_the_result_set_reports_07009() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};

        for err in [
            execute::column_out_of_range(2, 1),
            execute::column_index_must_be_positive(),
        ] {
            assert_eq!(
                OdbcError::from(err).sqlstate().as_str(),
                sql_state::INVALID_DESCRIPTOR_INDEX
            );
        }
    }

    /// A token whose coordinator is not listening, so its `DELETE` fails fast
    /// with a connection refusal rather than a timeout.
    fn token_to_nowhere() -> TrinoCancelToken {
        let client = ClientBuilder::new("test", "127.0.0.1")
            .port(1)
            .build()
            .expect("ClientBuilder::build performs no I/O");
        TrinoCancelToken {
            client: Arc::new(client),
            runtime: Arc::new(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Runtime::build performs no I/O"),
            ),
            state: Arc::new(CancelState::default()),
            liveness: Liveness::default(),
        }
    }

    /// `SQLCancel` and `SQL_ATTR_QUERY_TIMEOUT` both mean "stop this
    /// statement", and this flag is what `fetch` reads to stop. Setting it only
    /// once the `DELETE` has succeeded makes the deadline unenforceable in
    /// exactly the conditions that produce one: measured against a scripted
    /// coordinator whose cancel endpoint errors, a 3-second query timeout fired
    /// on schedule, `cancel` ran, the `DELETE` failed, and `SQLFetch` then
    /// paged 86,287 times over 40 seconds without returning. With the same
    /// server answering the `DELETE` normally it ended at 3.0s with `HYT00`.
    #[test]
    fn a_cancel_whose_delete_fails_still_stops_the_statement() {
        let token = token_to_nowhere();
        token
            .state
            .begin_query("20260801_000000_00001_x".to_string());

        let result = TrinoBackend::cancel(&token);

        assert!(
            result.is_err(),
            "a DELETE that did not reach the coordinator must still be reported"
        );
        assert!(
            TrinoBackend::is_cancelled(&token),
            "the statement must be marked cancelled even so, or nothing stops \
             the fetch loop"
        );
    }

    /// `TrinoError::Query`'s own `Display` is empty, because core walks its
    /// `source` when it builds the diagnostic. Reclassifying it to 08001 by way
    /// of `to_string()` therefore yields the bare words "query failed" and
    /// throws away both the cause and Trino's error code, which is every
    /// connect-time failure that is not an auth or timeout error: a malformed
    /// session property, an undecodable page, a 500 from a proxy.
    #[test]
    fn a_failed_connect_keeps_the_cause_that_explains_it() {
        use stackable_odbc_core::errors::OdbcError;

        let odbc_err = OdbcError::from(connection_failed(map_trino_error(
            query_error(46, "MALFORMED_SESSION_PROPERTY").into(),
        )));

        let cause = odbc_err.cause().expect("the cause must survive 08001");
        assert!(
            chain_text(&odbc_err).contains("MALFORMED_SESSION_PROPERTY"),
            "the diagnostic must name what failed, got: {cause}"
        );
    }

    #[test]
    fn a_failed_connect_keeps_trinos_error_code() {
        use stackable_odbc_core::errors::OdbcError;

        let odbc_err = OdbcError::from(connection_failed(map_trino_error(
            query_error(46, "MALFORMED_SESSION_PROPERTY").into(),
        )));

        assert_eq!(odbc_err.native_error(), 46);
    }

    /// The reclassification is the whole point: 08001 is valid only from the
    /// connection functions, and `validate_connection` is the one caller.
    #[test]
    fn a_failed_connect_still_reports_08001() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};

        let odbc_err = OdbcError::from(connection_failed(map_trino_error(
            query_error(46, "MALFORMED_SESSION_PROPERTY").into(),
        )));

        assert_eq!(
            odbc_err.sqlstate().as_str(),
            sql_state::CLIENT_UNABLE_TO_ESTABLISH_CONNECTION
        );
    }

    /// A variant that already says something useful must not be buried.
    #[test]
    fn a_failed_connect_keeps_a_plain_messages_text() {
        use stackable_odbc_core::errors::OdbcError;

        let odbc_err = OdbcError::from(connection_failed(TrinoError::General {
            message: "no runtime available".into(),
        }));

        assert!(
            chain_text(&odbc_err).contains("no runtime available"),
            "got: {}",
            chain_text(&odbc_err)
        );
    }

    /// The message an application reads, assembled the way
    /// `Diagnostics::push` assembles it: the error, then every cause.
    fn chain_text(err: &stackable_odbc_core::errors::OdbcError) -> String {
        let mut text = err.to_string();
        let mut cause: Option<&(dyn std::error::Error + 'static)> =
            err.cause().map(|e| e as &(dyn std::error::Error + 'static));
        while let Some(e) = cause {
            text.push_str(&format!(": {e}"));
            cause = e.source();
        }
        text
    }

    /// A failure that never came from the coordinator has no Trino code, and
    /// `0` is the spec's value for "no native code" rather than a made-up one.
    #[test]
    fn an_error_without_a_trino_code_reports_zero() {
        use stackable_odbc_core::errors::OdbcError;

        let odbc_err = OdbcError::from(TrinoError::General {
            message: "no runtime available".into(),
        });

        assert_eq!(odbc_err.native_error(), 0);
    }

    #[test]
    fn error_mapping_communication_link_failure_produces_08s01() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};
        let err = TrinoError::CommunicationLinkFailure {
            message: "connection refused".into(),
        };
        let odbc_err: OdbcError = err.into();
        assert_eq!(
            odbc_err.sqlstate().as_str(),
            sql_state::COMMUNICATION_LINK_FAILURE
        );
    }

    #[test]
    fn error_mapping_query_timeout_produces_hyt00() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};
        let err = TrinoError::QueryTimeout {
            message: "timed out".into(),
        };
        let odbc_err: OdbcError = err.into();
        assert_eq!(odbc_err.sqlstate().as_str(), sql_state::TIMEOUT_EXPIRED);
    }

    #[test]
    fn error_mapping_auth_failure_produces_28000() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};
        let err = TrinoError::AuthFailure {
            message: "HTTP 401: Unauthorized".into(),
        };
        let odbc_err: OdbcError = err.into();
        assert_eq!(odbc_err.sqlstate().as_str(), sql_state::INVALID_AUTH_SPEC);
    }

    #[test]
    fn error_mapping_auth_config_produces_28000() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};
        let err = TrinoError::AuthConfig {
            message: "both a password and an access token were supplied; provide only one".into(),
        };
        let odbc_err: OdbcError = err.into();
        assert_eq!(odbc_err.sqlstate().as_str(), sql_state::INVALID_AUTH_SPEC);
    }

    /// A refused or abandoned interactive login is an authentication failure.
    ///
    /// Without its own arm it falls into `map_trino_error`'s catch-all and
    /// arrives as `HY000`, which tells a tool nothing about what to do next.
    /// `28000` is also what `validate_connection` preserves rather than
    /// reclassifying to `08001`, so the code survives the connect it happened
    /// during.
    #[test]
    fn error_mapping_oauth2_failure_produces_28000() {
        use stackable_odbc_core::{errors::OdbcError, types::sql_state};

        let mapped = map_trino_error(trino_rust_client::error::Error::OAuth2(
            "OAuth2 login not completed within 5s".into(),
        ));

        assert!(
            matches!(mapped, TrinoError::AuthFailure { .. }),
            "an OAuth2 failure is an authentication failure, not {mapped:?}"
        );

        let odbc_err: OdbcError = mapped.into();
        assert_eq!(odbc_err.sqlstate().as_str(), sql_state::INVALID_AUTH_SPEC);
    }

    // -----------------------------------------------------------------------
    // Integration tests (require a live Trino instance)
    // -----------------------------------------------------------------------
    //
    // All integration tests share a single TrinoConnection (via OnceLock).
    // This mirrors production usage where one ODBC connection serves many
    // queries, and avoids rapid connect/disconnect cycles that expose Trino
    // coordinator timing sensitivity between independent reqwest connection
    // pools.

    fn shared_trino_conn() -> &'static TrinoConnection {
        use std::sync::OnceLock;
        static CONN: OnceLock<TrinoConnection> = OnceLock::new();
        CONN.get_or_init(|| {
            let params =
                ConnectParams::parse(&format!("{LIVE};Catalog=tpcds")).expect("parse params");
            TrinoBackend::connect(&params).expect("shared backend connection")
        })
    }

    // These tests create a separate TrinoConnection (with its own reqwest
    // pool) from the FFI integration tests. Running both groups against the
    // same Trino coordinator causes intermittent failures because the two
    // pools' TCP sockets can interfere at the server level. Use
    // `cargo test -- --ignored backend` to
    // run them in isolation. The FFI integration tests provide equivalent
    // coverage via the ODBC call stack.

    /// The `Backend` trait's own `exec_direct` path.
    ///
    /// Named so that no filter can select it and
    /// `ffi_integration_tests::exec_direct_select_and_fetch` (the same query
    /// through the C ABI) at the same time. `cargo test` filters by substring,
    /// and the two suites must never share a process: each opens its own
    /// reqwest connection pool, and two pools against one coordinator corrupt
    /// each other's TCP sockets (see the note above). Neither name is a
    /// substring of the other, which is what keeps `cargo test <either name>`
    /// selecting one suite.
    #[test]
    #[serial(backend)]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn backend_exec_direct_selects_and_fetches() {
        use stackable_odbc_core::types::CDataType;
        let conn = shared_trino_conn();
        let cancel = TrinoBackend::cancel_token(conn);
        let mut stmt =
            TrinoBackend::exec_direct(conn, &cancel, "SELECT 1 AS n").expect("exec_direct");

        assert_eq!(stmt.column_count(), 1);
        assert_eq!(stmt.describe_col(1).expect("describe_col").name(), "n");

        assert_eq!(stmt.fetch().expect("fetch"), FetchResult::Row);
        let val = stmt.get_data(1, CDataType::SLong).expect("get_data");
        assert!(
            matches!(*val, ColumnValue::I32(1) | ColumnValue::I64(1)),
            "expected 1, got {val:?}"
        );
        assert_eq!(stmt.fetch().expect("fetch 2"), FetchResult::NoData);
    }

    #[test]
    #[serial(backend)]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn streaming_large_result_fetches_all_pages() {
        use stackable_odbc_core::types::CDataType;
        let conn = shared_trino_conn();
        let cancel = TrinoBackend::cancel_token(conn);
        let mut stmt = TrinoBackend::exec_direct(
            conn,
            &cancel,
            "SELECT c_customer_sk FROM tpcds.sf1.customer WHERE c_customer_sk <= 15000",
        )
        .expect("exec_direct");

        assert_eq!(stmt.column_count(), 1);

        let mut count = 0usize;
        while let FetchResult::Row = stmt.fetch().expect("fetch") {
            let val = stmt.get_data(1, CDataType::SLong).expect("get_data");
            assert!(
                matches!(*val, ColumnValue::I32(_) | ColumnValue::I64(_)),
                "unexpected value: {val:?}"
            );
            count += 1;
        }
        assert!(count >= 10_000, "expected >= 10,000 rows, got {count}");
    }

    #[test]
    #[serial(backend)]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn cancel_mid_stream() {
        // This test uses its own connection (not shared_trino_conn) because
        // cancel leaves the reqwest connection pool with a dirty TCP socket
        // that has unread response bytes. Using a separate connection ensures
        // the dirty pool is destroyed when this test ends, rather than
        // poisoning subsequent tests on the shared connection.
        let params = ConnectParams::parse(&format!("{LIVE};Catalog=tpcds")).expect("parse params");
        let conn = TrinoBackend::connect(&params).expect("connect");
        let cancel = TrinoBackend::cancel_token(&conn);
        let mut stmt = TrinoBackend::exec_direct(
            &conn,
            &cancel,
            "SELECT c_customer_sk FROM tpcds.sf1.customer",
        )
        .expect("exec_direct");

        // Fetch a few rows to ensure the query is running.
        for _ in 0..5 {
            assert_eq!(stmt.fetch().expect("fetch"), FetchResult::Row);
        }

        let result = TrinoBackend::cancel(&cancel);
        assert!(result.is_ok(), "cancel failed: {result:?}");

        // `cancel` holds the token, not the statement, so it publishes the
        // cancellation through the token rather than clearing `next_uri`. The
        // statement must observe that on its next fetch and stop polling:
        // draining a cancelled query is what corrupts the pool.
        //
        // The observation is reported as `HY008`, not `NoData`. `NoData` says
        // "your result set ended", which is false when rows were discarded, and
        // it would let a query timeout enforced by cancelling arrive as an
        // empty result set with no diagnostic at all.
        let err = stmt
            .fetch()
            .expect_err("a cancelled statement must report the cancellation, not NoData");
        assert!(
            matches!(err, TrinoError::OperationCancelled { .. }),
            "expected OperationCancelled (HY008), got {err:?}"
        );
        assert!(
            stmt.next_uri.is_none(),
            "the cancelled statement must have dropped its next page URI"
        );
    }

    /// The scenario `Backend::CancelToken` exists for: `SQLCancel` arriving on
    /// a different thread from the one executing the statement.
    ///
    /// A `cancel(&mut Self::Statement)` signature could not express it at all:
    /// the executing thread holds that `&mut`. It also runs two threads inside
    /// `block_on` on the same *current-thread* runtime, which is the shape this
    /// driver's Tokio bridge has and the one place the design could deadlock
    /// instead of cancelling.
    #[test]
    #[serial(backend)]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn cancel_from_another_thread_while_fetching() {
        // Its own connection, for the dirty-socket reason `cancel_mid_stream`
        // documents above.
        let params = ConnectParams::parse(&format!("{LIVE};Catalog=tpcds")).expect("parse params");
        let conn = TrinoBackend::connect(&params).expect("connect");
        let cancel = Arc::new(TrinoBackend::cancel_token(&conn));

        // A query large enough that it is still streaming when the cancel
        // lands, so the cancelling thread really does contend for the runtime.
        let mut stmt = TrinoBackend::exec_direct(
            &conn,
            &cancel,
            "SELECT c_customer_sk FROM tpcds.sf1.customer",
        )
        .expect("exec_direct");

        assert_eq!(stmt.fetch().expect("first fetch"), FetchResult::Row);

        let canceller = {
            let cancel = Arc::clone(&cancel);
            std::thread::spawn(move || TrinoBackend::cancel(&cancel))
        };

        // Keep fetching until the cancellation is observed. This must
        // terminate: either the rows run out or the cancellation stops the
        // loop. A hang here is the deadlock this test is looking for.
        let mut rows = 0u64;
        let outcome = loop {
            match stmt.fetch() {
                Ok(FetchResult::Row) => rows += 1,
                other => break other,
            }
        };

        let cancelled = canceller.join().expect("cancelling thread panicked");
        assert!(
            cancelled.is_ok(),
            "cross-thread cancel failed: {cancelled:?}"
        );

        // `HY008` whichever way the race fell. Two paths reach it, depending on
        // whether a page request happened to be in flight when the `DELETE`
        // landed:
        //
        // - in flight: the coordinator fails that request with `USER_CANCELED`,
        //   which `map_trino_error` classifies;
        // - between requests: nothing was interrupted, so the next `fetch`
        //   finds only the token's flag and builds the same error from
        //   `cancelled_between_requests`.
        //
        // Both endings must report `HY008`. Which one a run takes is outside
        // anyone's control, but what the application is *told* must not depend
        // on that: accepting `NoData` for the between-requests case would let a
        // query timeout enforced by cancelling surface as an empty result set
        // with no diagnostic.
        let odbc = OdbcError::from(
            outcome.expect_err("a fetch stopped by SQLCancel must report the cancellation"),
        );
        assert_eq!(
            odbc.sqlstate(),
            stackable_odbc_core::types::SqlState::new(SQL_STATE_CANCELLED),
            "a fetch interrupted by SQLCancel must report HY008, got {odbc:?}"
        );

        // The proof the cancel took effect. tpcds.sf1.customer holds
        // 100,000 rows; had the cancel been a no-op the loop would have drained
        // all of them and every assertion above would pass vacuously.
        const CUSTOMER_ROWS: u64 = 100_000;
        assert!(
            rows < CUSTOMER_ROWS,
            "the cancel did not stop the stream: fetched all {rows} rows"
        );
        assert!(
            stmt.next_uri.is_none(),
            "the statement must not be left holding a next page URI, {rows} rows in"
        );

        // Not `fetch_failed`: a cancellation is not a failed fetch, so a
        // further fetch reports the cancellation again rather than the `24000`
        // an abandoned result set would give. The distinction is what keeps the
        // handle re-executable, and a re-execute arrives with a fresh token,
        // so the flag does not follow it.
        let again = OdbcError::from(
            stmt.fetch()
                .expect_err("a cancelled statement stays cancelled until it is re-executed"),
        );
        assert_eq!(
            again.sqlstate(),
            stackable_odbc_core::types::SqlState::new(SQL_STATE_CANCELLED),
            "expected HY008 again, got {again:?}"
        );
    }

    /// Guards SQL_DBMS_VER: it must be queried from the server, not a frozen
    /// literal such as "467", which is wrong against every coordinator that is
    /// not 467 and malformed against the spec's ##.##.#### requirement
    /// regardless.
    #[test]
    #[ignore = "requires Trino at localhost:8443; run with: cargo test -- --ignored backend"]
    fn dbms_version_is_read_from_the_server() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        assert!(
            !conn.dbms_version.is_empty(),
            "the version probe returned nothing"
        );
        let prefix = conn.dbms_version.split(' ').next().unwrap_or("");
        let parts: Vec<&str> = prefix.split('.').collect();
        assert_eq!(
            parts.len(),
            3,
            "SQL_DBMS_VER must start with ##.##.####, got {:?}",
            conn.dbms_version
        );
        assert!(
            parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit())),
            "SQL_DBMS_VER prefix must be all digits and dots: {:?}",
            conn.dbms_version
        );
    }

    // The transaction scenarios below name the `hive` catalog for their
    // writes. It is the only connector Trino ships that accepts a write
    // outside autocommit; `tpcds` and `postgresql` answer
    // AUTOCOMMIT_WRITE_CONFLICT. See the hive catalog section in AGENTS.md.

    /// A transaction-state error from the client is not a server-side query
    /// rejection, and must not be reported as one: `TrinoError::Query` carries
    /// a native error code it would have to invent.
    #[test]
    fn a_client_transaction_error_is_not_reported_as_a_query_failure() {
        let mapped = map_trino_error(trino_rust_client::error::Error::Transaction(
            "a transaction is already active".to_string(),
        ));
        assert!(
            !matches!(mapped, TrinoError::Query { .. }),
            "expected a general error, got {mapped:?}"
        );
        assert!(
            mapped
                .to_string()
                .contains("a transaction is already active"),
            "the client's own message has to survive: {mapped}"
        );
    }

    /// Manual-commit mode records the mode and issues nothing: the transaction
    /// opens at the first statement, not inside `SQLSetConnectAttr`.
    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn set_autocommit_off_opens_no_transaction_by_itself() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        TrinoBackend::set_autocommit(&conn, false).expect("manual-commit mode is supported");
        assert!(!conn.in_transaction());
    }

    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn a_statement_opens_the_transaction_in_manual_commit_mode() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        let cancel = TrinoBackend::cancel_token(&conn);

        TrinoBackend::set_autocommit(&conn, false).expect("manual-commit mode is supported");
        execute::exec_direct(&conn, &cancel, "SELECT 1").expect("query runs");
        assert!(conn.in_transaction(), "the first statement opens it");

        TrinoBackend::end_tran(&conn, false).expect("rollback");
        assert!(!conn.in_transaction());
    }

    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn autocommit_mode_opens_no_transaction() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        let cancel = TrinoBackend::cancel_token(&conn);
        execute::exec_direct(&conn, &cancel, "SELECT 1").expect("query runs");
        assert!(!conn.in_transaction());
    }

    /// `COMMIT` with nothing open is `NOT_IN_TRANSACTION` on the wire, while
    /// `SQLEndTran` is required to succeed, so neither may reach the
    /// coordinator.
    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn end_tran_is_a_no_op_when_no_transaction_is_open() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        TrinoBackend::end_tran(&conn, true).expect("a commit with nothing open succeeds");
        TrinoBackend::end_tran(&conn, false).expect("so does a rollback");
    }

    /// The contract in one test: a write inside a transaction, discarded.
    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn a_rollback_discards_a_write() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        let cancel = TrinoBackend::cancel_token(&conn);
        let table = "hive.tx.backend_rollback_probe";

        exec(&conn, &cancel, &format!("DROP TABLE IF EXISTS {table}"));
        exec(
            &conn,
            &cancel,
            &format!("CREATE TABLE {table} (id integer)"),
        );

        TrinoBackend::set_autocommit(&conn, false).expect("manual-commit mode is supported");
        exec(&conn, &cancel, &format!("INSERT INTO {table} VALUES (1)"));
        TrinoBackend::end_tran(&conn, false).expect("rollback");
        TrinoBackend::set_autocommit(&conn, true).expect("back to autocommit");

        assert_eq!(
            count_rows(&conn, table),
            0,
            "the rolled-back insert must be gone"
        );
        exec(&conn, &cancel, &format!("DROP TABLE IF EXISTS {table}"));
    }

    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn a_commit_publishes_a_write() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        let cancel = TrinoBackend::cancel_token(&conn);
        let table = "hive.tx.backend_commit_probe";

        exec(&conn, &cancel, &format!("DROP TABLE IF EXISTS {table}"));
        exec(
            &conn,
            &cancel,
            &format!("CREATE TABLE {table} (id integer)"),
        );

        TrinoBackend::set_autocommit(&conn, false).expect("manual-commit mode is supported");
        exec(&conn, &cancel, &format!("INSERT INTO {table} VALUES (1)"));
        TrinoBackend::end_tran(&conn, true).expect("commit");
        TrinoBackend::set_autocommit(&conn, true).expect("back to autocommit");

        assert_eq!(count_rows(&conn, table), 1, "the committed insert survives");
        exec(&conn, &cancel, &format!("DROP TABLE IF EXISTS {table}"));
    }

    /// The abort flag describes the transaction that is open *now*, so opening
    /// one clears whatever was recorded before it existed.
    ///
    /// Manual-commit mode is set by `SQLSetConnectAttr` and a transaction opens
    /// at the first statement that needs one, so there is a window with the mode
    /// on and nothing begun. A catalog function or `DESCRIBE INPUT` failing in
    /// that window reaches `note_statement_error`, and nothing used to clear
    /// what it set: `ended` runs only from `end_tran`, which returns early when
    /// nothing is open. The next transaction was then born aborted, and
    /// committing it rolled back statements that had all succeeded.
    #[test]
    fn a_new_transaction_does_not_inherit_an_earlier_abort() {
        let txn = TransactionState::default();
        txn.set_autocommit(false);

        // The window: manual-commit mode, nothing open, something fails.
        txn.note_statement_error();
        assert!(txn.aborted(), "the flag is set with no transaction open");

        txn.begun();
        assert!(
            !txn.aborted(),
            "a transaction that has just opened cannot already be aborted"
        );
    }

    /// `end_tran` reads the flag only when a transaction is open, and clears it
    /// on the path where none is. Together with `begun` that makes the flag
    /// unobservable outside the life of a transaction.
    #[test]
    fn ending_nothing_clears_a_stale_abort() {
        let txn = TransactionState::default();
        txn.set_autocommit(false);
        txn.note_statement_error();

        // What `end_tran`'s early return does.
        txn.begun();
        assert!(!txn.aborted());
    }

    /// A real abort still survives to the commit that has to refuse. The fix
    /// above must not have turned the flag off for the case it exists for.
    #[test]
    fn an_abort_inside_the_transaction_still_reaches_the_commit() {
        let txn = TransactionState::default();
        txn.set_autocommit(false);
        txn.begun();

        txn.note_statement_error();
        assert!(
            txn.aborted(),
            "a statement failing inside the open transaction still aborts it"
        );

        txn.ended();
        assert!(!txn.aborted(), "ending the transaction clears it");
    }

    /// Autocommit mode records nothing: each statement stands alone, so one
    /// failure says nothing about the next.
    #[test]
    fn autocommit_mode_records_no_abort() {
        let txn = TransactionState::default();
        assert!(txn.autocommit(), "ODBC's default");
        txn.note_statement_error();
        assert!(!txn.aborted());
    }

    /// The whole sequence the offline tests above model, against a coordinator.
    ///
    /// A failure between `SQL_AUTOCOMMIT_OFF` and the first statement used to
    /// poison the transaction that had not opened yet, so this commit rolled
    /// back and reported `25S03` for statements that had all succeeded.
    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn a_failure_before_the_transaction_opens_does_not_doom_it() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        let cancel = TrinoBackend::cancel_token(&conn);

        TrinoBackend::set_autocommit(&conn, false).expect("manual-commit mode is supported");
        assert!(
            !conn.in_transaction(),
            "the mode alone opens nothing; the first statement does"
        );

        // The kind of failure `describe_param` and the catalog functions can
        // produce: it reaches `statement_error`, and no transaction is open.
        assert!(
            query_all_rows(&conn, "SELECT * FROM no_such_catalog.s.t".to_string()).is_err(),
            "an unresolvable catalog must fail"
        );

        execute::exec_direct(&conn, &cancel, "SELECT 1").expect("opens the transaction");
        assert!(conn.in_transaction());
        assert!(
            !conn.txn.aborted(),
            "the transaction opened after the failure and did not inherit it"
        );

        TrinoBackend::end_tran(&conn, true)
            .expect("a transaction whose statements all succeeded must commit");
    }

    /// Switching to autocommit records the mode even when the commit it has to
    /// make first fails, so the driver and the application do not disagree
    /// about which mode the connection is in.
    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn switching_to_autocommit_records_the_mode_even_when_the_commit_fails() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        let cancel = TrinoBackend::cancel_token(&conn);

        TrinoBackend::set_autocommit(&conn, false).expect("manual-commit mode is supported");
        execute::exec_direct(&conn, &cancel, "SELECT 1").expect("opens the transaction");
        assert!(
            query_all_rows(&conn, "SELECT 1/0".to_string()).is_err(),
            "division by zero must fail"
        );
        assert!(conn.txn.aborted());

        // Trino refuses to commit an aborted transaction, so this reports the
        // failure. The mode must still have moved: `end_tran` has already sent
        // the rollback by the time it returns the error.
        assert!(
            TrinoBackend::set_autocommit(&conn, true).is_err(),
            "committing an aborted transaction must be reported as the failure it is"
        );
        assert!(
            conn.txn.autocommit(),
            "the connection was left in manual-commit mode after being told the \
             switch to autocommit failed; the next statement would then open a \
             transaction the application never asked for"
        );
        assert!(
            !conn.in_transaction(),
            "the rollback end_tran sent freed the session"
        );
    }

    /// Trino aborts the whole transaction on any statement error, so the
    /// driver has to know the transaction is dead before `SQLEndTran` asks it
    /// to commit.
    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn a_failed_statement_aborts_the_transaction() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        let cancel = TrinoBackend::cancel_token(&conn);

        TrinoBackend::set_autocommit(&conn, false).expect("manual-commit mode is supported");
        execute::exec_direct(&conn, &cancel, "SELECT 1").expect("opens the transaction");
        // Through `query_all_rows`, because `exec_direct` alone does not see
        // this failure: Trino sends column metadata before it has evaluated a
        // row, so the statement is created and the division fails while its
        // pages are read.
        assert!(
            query_all_rows(&conn, "SELECT 1/0".to_string()).is_err(),
            "division by zero must fail"
        );

        assert!(
            conn.txn.aborted(),
            "any statement error aborts a Trino transaction"
        );
        TrinoBackend::end_tran(&conn, false).expect("rollback frees the session");
    }

    /// Committing an aborted transaction reports the failure it is, rolls back
    /// so the session survives, and reports `25S03` so the Driver Manager does
    /// not suspend a connection that is perfectly usable.
    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn committing_an_aborted_transaction_reports_25s03_and_frees_the_session() {
        use stackable_odbc_core::types::sql_state;

        let params = ConnectParams::parse(LIVE).unwrap();
        let conn = TrinoBackend::connect(&params).unwrap();
        let cancel = TrinoBackend::cancel_token(&conn);

        TrinoBackend::set_autocommit(&conn, false).expect("manual-commit mode is supported");
        execute::exec_direct(&conn, &cancel, "SELECT 1").expect("opens the transaction");
        // Through `query_all_rows`, because `exec_direct` alone does not see
        // this failure: Trino sends column metadata before it has evaluated a
        // row, so the statement is created and the division fails while its
        // pages are read.
        assert!(
            query_all_rows(&conn, "SELECT 1/0".to_string()).is_err(),
            "division by zero must fail"
        );

        let Err(err) = TrinoBackend::end_tran(&conn, true) else {
            panic!("committing an aborted transaction must not report success");
        };
        assert_eq!(
            OdbcError::from(err).sqlstate().as_str(),
            sql_state::TRANSACTION_ROLLED_BACK
        );
        assert!(
            !conn.in_transaction(),
            "the rollback has to have run, or every later statement fails"
        );

        TrinoBackend::set_autocommit(&conn, true).expect("back to autocommit");
        execute::exec_direct(&conn, &cancel, "SELECT 1").expect("the session recovered");
    }

    /// An abandoned transaction holds coordinator state until Trino's idle
    /// timeout, so disconnecting rolls it back.
    #[test]
    #[ignore = "requires Trino; run in isolation: cargo test -- --ignored backend"]
    fn disconnect_rolls_back_an_open_transaction() {
        let params = ConnectParams::parse(LIVE).unwrap();
        let mut conn = TrinoBackend::connect(&params).unwrap();
        let cancel = TrinoBackend::cancel_token(&conn);

        TrinoBackend::set_autocommit(&conn, false).expect("manual-commit mode is supported");
        execute::exec_direct(&conn, &cancel, "SELECT 1").expect("opens the transaction");
        assert!(conn.in_transaction());

        TrinoBackend::disconnect(&mut conn).expect("disconnect succeeds");
        assert!(!conn.in_transaction());
    }

    /// Run a statement for its effect, failing with the SQL that broke rather
    /// than a bare unwrap.
    fn exec(conn: &TrinoConnection, cancel: &TrinoCancelToken, sql: &str) {
        if let Err(e) = execute::exec_direct(conn, cancel, sql) {
            panic!("{sql} failed: {e}");
        }
    }

    /// `SELECT count(*)` through the query path the catalog functions use.
    fn count_rows(conn: &TrinoConnection, table: &str) -> i64 {
        let rows: Vec<trino_rust_client::Row> =
            query_all_rows(conn, format!("SELECT count(*) FROM {table}")).expect("count runs");
        rows.first()
            .and_then(|r| r.clone().into_json().first().and_then(|v| v.as_i64()))
            .expect("count(*) returns one integer")
    }
}
