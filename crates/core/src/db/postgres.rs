//! PostgreSQL: connecting, its catalog queries, object sources, routine calls and value
//! decoding.

use std::fmt::Write as _;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool, PgRow, PgSslMode, PgValueFormat};
use sqlx::types::chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use sqlx::types::{JsonValue, Uuid};
use sqlx::{Executor, Row, TypeInfo, ValueRef};

use super::connect::{extra_roots, pool_options};
use super::decode::{bytes, decode_first, fallback, float, text, type_name_or_return};
use super::{
    Dialect, ForeignKey, ObjectInfo, ObjectKind, ParamMode, Parameter, PrimaryKey, SchemaRelations,
    Source, call_head, objects, parameters, sql_comment, unsupported,
};
use crate::config::{Adapter, Connection, TlsMode};

/// Each query returns schema, name and detail.
const OBJECTS: &[(ObjectKind, &str)] = &[
    (
        ObjectKind::Function,
        "SELECT n.nspname::text, p.proname::text, pg_get_function_identity_arguments(p.oid)::text \
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
         WHERE p.prokind = 'f' AND n.nspname NOT LIKE 'pg\\_%' \
         AND n.nspname <> 'information_schema' AND NOT EXISTS \
         (SELECT 1 FROM pg_depend d WHERE d.objid = p.oid AND d.deptype = 'e') \
         ORDER BY 1, 2, 3",
    ),
    (
        ObjectKind::Procedure,
        "SELECT n.nspname::text, p.proname::text, pg_get_function_identity_arguments(p.oid)::text \
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
         WHERE p.prokind = 'p' AND n.nspname NOT LIKE 'pg\\_%' \
         AND n.nspname <> 'information_schema' AND NOT EXISTS \
         (SELECT 1 FROM pg_depend d WHERE d.objid = p.oid AND d.deptype = 'e') \
         ORDER BY 1, 2, 3",
    ),
    (
        ObjectKind::Sequence,
        "SELECT sequence_schema::text, sequence_name::text, data_type::text \
         FROM information_schema.sequences \
         WHERE sequence_schema NOT LIKE 'pg\\_%' AND sequence_schema <> 'information_schema' \
         ORDER BY 1, 2",
    ),
    (
        ObjectKind::Type,
        "SELECT n.nspname::text, t.typname::text, \
         CASE t.typtype WHEN 'e' THEN 'enum' WHEN 'd' THEN 'domain' WHEN 'r' THEN 'range' \
         ELSE 'composite' END::text \
         FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE (t.typtype IN ('e', 'd', 'r') OR (t.typtype = 'c' AND EXISTS \
         (SELECT 1 FROM pg_class c WHERE c.oid = t.typrelid AND c.relkind = 'c'))) \
         AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' AND NOT EXISTS \
         (SELECT 1 FROM pg_depend d WHERE d.objid = t.oid AND d.deptype = 'e') \
         ORDER BY 1, 2",
    ),
    (
        ObjectKind::Extension,
        "SELECT n.nspname::text, e.extname::text, e.extversion::text \
         FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
         WHERE n.nspname NOT LIKE 'pg\\_%' ORDER BY 1, 2",
    ),
    (
        ObjectKind::Trigger,
        // The detail must match TRIGGER_DEF's: trigger names are unique per table only.
        "SELECT n.nspname::text, t.tgname::text, ('on ' || c.relname)::text \
         FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE NOT t.tgisinternal AND n.nspname NOT LIKE 'pg\\_%' \
         AND n.nspname <> 'information_schema' ORDER BY 1, 2, 3",
    ),
];

/// Picks one routine: `$1` schema, `$2` name, `$3` kind (`f` or `p`), and `$4` the
/// identity arguments the listing showed, which choose among overloads.
const ROUTINE: &str = "SELECT p.oid::bigint FROM pg_proc p \
     JOIN pg_namespace n ON n.oid = p.pronamespace \
     WHERE n.nspname = $1 AND p.proname = $2 AND p.prokind = $3::\"char\" \
     ORDER BY (pg_get_function_identity_arguments(p.oid) = $4) DESC, p.oid LIMIT 1";

/// `$1` schema, `$2` name, `$3` the listing's detail, `on <table>`.
const TRIGGER_DEF: &str = "SELECT pg_get_triggerdef(t.oid, true) \
     FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
     JOIN pg_namespace n ON n.oid = c.relnamespace \
     WHERE n.nspname = $1 AND t.tgname = $2 AND NOT t.tgisinternal \
     ORDER BY (('on ' || c.relname) = $3) DESC, t.oid LIMIT 1";

const VIEW_DEF: &str = "SELECT pg_get_viewdef(c.oid, true) \
     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
     WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'v'";

/// information_schema names a routine `<name>_<oid>`, with the name cut short when it
/// is long, so this matches on the oid.
const PARAMETERS: &str = "SELECT COALESCE(x.parameter_mode, 'IN')::text, \
     COALESCE(x.parameter_name, '')::text, \
     (CASE WHEN x.data_type = 'USER-DEFINED' THEN x.udt_name \
     WHEN x.data_type = 'ARRAY' THEN substr(x.udt_name, 2) || '[]' \
     ELSE x.data_type END)::text \
     FROM information_schema.parameters x \
     WHERE x.specific_schema = $1 AND x.specific_name LIKE '%\\_' || $2::bigint::text \
     ORDER BY x.ordinal_position";

pub(super) const DIALECT: Dialect = Dialect {
    read_only_begin: "BEGIN READ ONLY",
    read_only_end: "ROLLBACK",
    objects: OBJECTS,
    describe_empty: true,
};

/// Ends any transaction a run left open, such as one it began, or one a failed
/// statement aborted, so the connection goes back to the pool without one. Returns
/// whether there was one, to tell the user.
///
/// The driver doesn't expose the server's transaction status, so this asks: sent as a
/// simple query outside a transaction, a statement starts its own, at the same moment;
/// inside one, the transaction started earlier. In one a failed statement aborted, any
/// query is refused with `in_failed_sql_transaction`. The answer only decides whether
/// to tell: two times in the same microsecond would read as no transaction, so
/// `ROLLBACK` is sent either way (with none open, PostgreSQL only warns).
pub(super) async fn end_transaction(
    conn: &mut PgConnection,
    _script_left_open: bool,
) -> Result<bool> {
    const IN_FAILED_TRANSACTION: &str = "25P02";
    let open = match sqlx::raw_sql("SELECT now() <> statement_timestamp()")
        .fetch_one(&mut *conn)
        .await
    {
        Ok(row) => row.try_get::<bool, _>(0)?,
        Err(e)
            if e.as_database_error().and_then(|e| e.code()).as_deref()
                == Some(IN_FAILED_TRANSACTION) =>
        {
            true
        }
        Err(e) => return Err(e.into()),
    };
    conn.execute("ROLLBACK").await?;
    Ok(open)
}

/// The server's process ID for `conn`, used by [`cancel`] to stop a running query.
pub(super) async fn backend_pid(conn: &mut PgConnection) -> Option<i32> {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *conn)
        .await
        .ok()
}

/// Asks PostgreSQL to cancel the query running on backend `pid`, over another
/// connection from `pool`. Best effort: any user can cancel their own backend.
pub(super) async fn cancel(pool: &PgPool, pid: Option<i32>) {
    if let Some(pid) = pid {
        let _ = sqlx::query("SELECT pg_cancel_backend($1)")
            .bind(pid)
            .execute(pool)
            .await;
    }
}

pub(super) async fn column_names(pool: &PgPool) -> Result<Vec<(String,)>> {
    Ok(sqlx::query_as(
        "SELECT DISTINCT column_name::text FROM information_schema.columns \
         WHERE table_schema NOT IN ('pg_catalog', 'information_schema') \
         ORDER BY 1 LIMIT 5000",
    )
    .fetch_all(pool)
    .await?)
}

/// Schema, name and `table_type` of every table and view.
pub(super) async fn tables(pool: &PgPool) -> Result<Vec<(String, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT table_schema::text, table_name::text, table_type::text \
         FROM information_schema.tables \
         WHERE table_schema NOT IN ('pg_catalog', 'information_schema') \
         ORDER BY 1, 2",
    )
    .fetch_all(pool)
    .await?)
}

/// Name, type and `YES` or `NO` for nullable, of each column; `schema` defaults to
/// `public`.
pub(super) async fn columns(
    pool: &PgPool,
    schema: Option<&str>,
    table: &str,
) -> Result<Vec<(String, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT column_name::text, data_type::text, is_nullable::text \
         FROM information_schema.columns \
         WHERE table_schema = $1 AND table_name = $2 ORDER BY ordinal_position",
    )
    .bind(schema.unwrap_or("public"))
    .bind(table)
    .fetch_all(pool)
    .await?)
}

/// Foreign keys and primary keys across user schemas, read directly from `pg_catalog`
/// so large schemas stay fast.
pub(super) async fn relationships(pool: &PgPool) -> Result<SchemaRelations> {
    let fk_rows: Vec<(String, String, String, String, String, String, String)> = sqlx::query_as(
        "SELECT con.conname::text, \
                fn.nspname::text, fc.relname::text, fa.attname::text, \
                tn.nspname::text, tc.relname::text, ta.attname::text \
         FROM pg_catalog.pg_constraint con \
         JOIN pg_catalog.pg_class fc ON fc.oid = con.conrelid \
         JOIN pg_catalog.pg_namespace fn ON fn.oid = fc.relnamespace \
         JOIN pg_catalog.pg_class tc ON tc.oid = con.confrelid \
         JOIN pg_catalog.pg_namespace tn ON tn.oid = tc.relnamespace \
         JOIN LATERAL unnest(con.conkey, con.confkey) WITH ORDINALITY AS k(fatt, tatt, ord) ON true \
         JOIN pg_catalog.pg_attribute fa ON fa.attrelid = con.conrelid AND fa.attnum = k.fatt \
         JOIN pg_catalog.pg_attribute ta ON ta.attrelid = con.confrelid AND ta.attnum = k.tatt \
         WHERE con.contype = 'f' \
           AND fn.nspname NOT IN ('pg_catalog', 'information_schema') \
         ORDER BY 2, 3, 1, k.ord",
    )
    .fetch_all(pool)
    .await?;

    let pk_rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT n.nspname::text, c.relname::text, a.attname::text \
         FROM pg_catalog.pg_constraint con \
         JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN LATERAL unnest(con.conkey) WITH ORDINALITY AS k(att, ord) ON true \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.att \
         WHERE con.contype = 'p' \
           AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
         ORDER BY 1, 2, k.ord",
    )
    .fetch_all(pool)
    .await?;

    Ok(SchemaRelations {
        foreign_keys: fk_rows
            .into_iter()
            .map(
                |(name, from_schema, from_table, from_column, to_schema, to_table, to_column)| {
                    ForeignKey {
                        name,
                        from_schema,
                        from_table,
                        from_column,
                        to_schema,
                        to_table,
                        to_column,
                    }
                },
            )
            .collect(),
        primary_keys: pk_rows
            .into_iter()
            .map(|(schema, table, column)| PrimaryKey {
                schema,
                table,
                column,
            })
            .collect(),
    })
}

pub(super) async fn list_objects(pool: &PgPool) -> Vec<ObjectInfo> {
    let mut found = Vec::new();
    for &(kind, sql) in DIALECT.objects {
        let rows = sqlx::query_as(sql)
            .fetch_all(pool)
            .await
            .unwrap_or_default();
        found.extend(objects(kind, rows));
    }
    found
}

/// Functions and procedures from `pg_get_functiondef`, triggers from
/// `pg_get_triggerdef`, and views from `pg_get_viewdef`, which gives only the query.
pub(super) async fn object_definition(pool: &PgPool, object: &ObjectInfo) -> Result<Source> {
    let ObjectInfo {
        schema,
        kind,
        name,
        detail,
    } = object;
    Ok(match kind {
        ObjectKind::Function | ObjectKind::Procedure => {
            let oid = routine(pool, object).await?;
            sqlx::query_scalar("SELECT pg_get_functiondef($1::bigint::oid)")
                .bind(oid)
                .fetch_optional(pool)
                .await?
        }
        ObjectKind::Trigger => {
            sqlx::query_scalar(TRIGGER_DEF)
                .bind(schema)
                .bind(name)
                .bind(detail)
                .fetch_optional(pool)
                .await?
        }
        ObjectKind::View => {
            let body: Source = sqlx::query_scalar(VIEW_DEF)
                .bind(schema)
                .bind(name)
                .fetch_optional(pool)
                .await?;
            let quote = |ident: &str| Adapter::Postgres.quote_ident(ident);
            body.map(|body| {
                body.map(|body| {
                    let target = format!("{}.{}", quote(schema), quote(name));
                    format!("CREATE VIEW {target} AS\n{}", body.trim_start())
                })
            })
        }
        _ => return Err(unsupported(*kind)),
    })
}

/// A call of the routine `object` names, with its parameters read from the catalog.
pub(super) async fn call_template(pool: &PgPool, object: &ObjectInfo) -> Result<String> {
    let oid = routine(pool, object).await?;
    let rows = sqlx::query_as(PARAMETERS)
        .bind(&object.schema)
        .bind(oid)
        .fetch_all(pool)
        .await?;
    Ok(call_sql(
        object.kind,
        &object.schema,
        &object.name,
        &parameters(rows),
    ))
}

/// The oid of the function or procedure `object` names, as a `bigint`.
async fn routine(pool: &PgPool, object: &ObjectInfo) -> Result<i64> {
    let prokind = match object.kind {
        ObjectKind::Procedure => "p",
        _ => "f",
    };
    sqlx::query_scalar(ROUTINE)
        .bind(&object.schema)
        .bind(&object.name)
        .bind(prokind)
        .bind(&object.detail)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| {
            let kind = object.kind.singular();
            anyhow!("{kind} {}.{} not found", object.schema, object.name)
        })
}

/// See [`super::Db::call_template`]. Output parameters take no value: a procedure takes
/// `NULL` in their place, as PostgreSQL requires, and a function leaves them out.
fn call_sql(kind: ObjectKind, schema: &str, name: &str, params: &[Parameter]) -> String {
    let args: Vec<String> = params
        .iter()
        .filter_map(|param| {
            let note = |mode: &str| sql_comment(&[mode, &param.name, &param.data_type]);
            match param.mode {
                ParamMode::Out if kind == ObjectKind::Function => None,
                ParamMode::Out => Some(format!("NULL {}", note("OUT"))),
                ParamMode::InOut => Some(note("INOUT")),
                ParamMode::Variadic => Some(note("VARIADIC")),
                ParamMode::In => Some(note("")),
            }
        })
        .collect();
    let head = call_head(Adapter::Postgres, kind, schema, name);
    format!("{head}({});", args.join(", "))
}

pub(super) fn value(row: &PgRow, i: usize) -> Value {
    let type_name = type_name_or_return!(row, i);
    if type_name == "NUMERIC"
        && let Some(n) = row.try_get_raw(i).ok().and_then(|raw| match raw.format() {
            PgValueFormat::Text => raw.as_str().ok().map(str::to_owned),
            PgValueFormat::Binary => numeric(raw.as_bytes().ok()?),
        })
    {
        return Value::String(n);
    }
    decode_first!(row, i;
        bool => |v: bool| json!(v),
        i16 => |v: i16| json!(v),
        i32 => |v: i32| json!(v),
        i64 => |v: i64| json!(v),
        f32 => float,
        f64 => float,
        String => Value::String,
        Uuid => text,
        JsonValue => |v| v,
        NaiveDateTime => text,
        DateTime<Utc> => text,
        NaiveDate => text,
        NaiveTime => text,
        Vec<u8> => bytes,
    );
    fallback(row, i, &type_name)
}

/// A NUMERIC in PostgreSQL's binary form, as PostgreSQL prints it: every digit, to its
/// scale, and `NaN` or `Infinity`. No Rust decimal type holds them all (a NUMERIC can
/// have 131072 digits before the point). `None` if the bytes aren't a NUMERIC.
///
/// The form is four 16-bit words, the count of base-10000 digits, the weight of the
/// first (its power of 10000), the sign and the scale (decimal places shown), then the
/// digits.
fn numeric(bytes: &[u8]) -> Option<String> {
    const POSITIVE: u16 = 0x0000;
    const NEGATIVE: u16 = 0x4000;
    const NAN: u16 = 0xC000;
    const INFINITY: u16 = 0xD000;
    const NEGATIVE_INFINITY: u16 = 0xF000;
    let word = |at: usize| {
        let pair = bytes.get(at * 2..at * 2 + 2)?;
        Some(u16::from_be_bytes([pair[0], pair[1]]))
    };
    let count = usize::from(word(0)?);
    let weight = i64::from(word(1)? as i16);
    let scale = usize::from(word(3)?);
    match word(2)? {
        NAN => return Some("NaN".into()),
        INFINITY => return Some("Infinity".into()),
        NEGATIVE_INFINITY => return Some("-Infinity".into()),
        POSITIVE | NEGATIVE => {}
        _ => return None,
    }
    if bytes.len() != (4 + count) * 2 {
        return None;
    }
    // The digit worth 10000^(weight - at); zero outside the ones sent.
    let digit = |at: i64| match usize::try_from(at) {
        Ok(at) if at < count => word(4 + at).filter(|d| *d < 10_000),
        _ => Some(0),
    };
    let mut out = String::new();
    if word(2)? == NEGATIVE {
        out.push('-');
    }
    if weight < 0 {
        out.push('0');
    }
    for at in 0..=weight {
        let d = digit(at)?;
        if at == 0 {
            write!(out, "{d}").ok()?;
        } else {
            write!(out, "{d:04}").ok()?;
        }
    }
    if scale > 0 {
        let mut fraction = String::with_capacity(scale + 4);
        let mut at = weight + 1;
        while fraction.len() < scale {
            write!(fraction, "{:04}", digit(at)?).ok()?;
            at += 1;
        }
        fraction.truncate(scale);
        out.push('.');
        out.push_str(&fraction);
    }
    Some(out)
}

/// Options to reach `conn` at `host:port`, which is the local end of the tunnel when
/// there is one.
pub(super) fn options(
    conn: &Connection,
    host: &str,
    port: u16,
    password: Option<&str>,
) -> PgConnectOptions {
    let mut opts = PgConnectOptions::new()
        .host(host)
        .port(port)
        .username(&conn.user)
        .ssl_mode(match conn.tls {
            TlsMode::Prefer => PgSslMode::Prefer,
            TlsMode::Require => PgSslMode::Require,
            TlsMode::Verify => PgSslMode::VerifyFull,
        });
    if !conn.database.is_empty() {
        opts = opts.database(&conn.database);
    }
    if let Some(pw) = password {
        opts = opts.password(pw);
    }
    if let Some(pem) = extra_roots(conn) {
        opts = opts.ssl_root_cert_from_pem(pem.to_vec());
    }
    opts
}

/// Opens `conn`'s pool at `host:port`.
pub(super) async fn connect(
    conn: &Connection,
    host: &str,
    port: u16,
    password: Option<&str>,
) -> Result<PgPool> {
    Ok(pool_options()
        .connect_with(options(conn, host, port, password))
        .await?)
}

/// What the pool's new connections open with from now on, such as a renewed password.
pub(super) fn renew(
    pool: &PgPool,
    conn: &Connection,
    host: &str,
    port: u16,
    password: Option<&str>,
) {
    pool.set_connect_options(options(conn, host, port, password));
}

#[cfg(test)]
mod tests {
    use super::super::tests::param;
    use super::*;

    /// A NUMERIC's binary form: digit count, weight, sign, scale, digits.
    fn binary(weight: i16, sign: u16, scale: u16, digits: &[u16]) -> Vec<u8> {
        let head = [digits.len() as u16, weight as u16, sign, scale];
        head.iter()
            .chain(digits)
            .flat_map(|word| word.to_be_bytes())
            .collect()
    }

    #[test]
    fn numerics_print_every_digit_to_their_scale() {
        let cases: [(Vec<u8>, &str); 9] = [
            (binary(0, 0, 2, &[1, 5000]), "1.50"),
            (binary(0, 0, 2, &[]), "0.00"),
            (binary(0, 0, 0, &[]), "0"),
            (binary(-1, 0x4000, 3, &[10]), "-0.001"),
            (binary(1, 0, 0, &[1]), "10000"),
            (binary(2, 0, 0, &[12, 3456, 7890]), "1234567890"),
            (
                binary(-10, 0, 39, &[10]),
                "0.000000000000000000000000000000000000001",
            ),
            (binary(0, 0xC000, 0, &[]), "NaN"),
            (binary(0, 0xF000, 0, &[]), "-Infinity"),
        ];
        for (bytes, shown) in cases {
            assert_eq!(numeric(&bytes).as_deref(), Some(shown));
        }
        assert_eq!(
            numeric(&binary(0, 0xD000, 0, &[])).as_deref(),
            Some("Infinity")
        );
        // Not a NUMERIC: cut short, an unknown sign, a digit out of range.
        assert_eq!(numeric(&binary(0, 0, 0, &[1])[..9]), None);
        assert_eq!(numeric(&binary(0, 0x1234, 0, &[1])), None);
        assert_eq!(numeric(&binary(0, 0, 0, &[10_000])), None);
    }

    #[test]
    fn a_procedure_passes_null_for_outputs() {
        let params = [
            param(ParamMode::In, "job_id", "integer"),
            param(ParamMode::InOut, "note", "text"),
            param(ParamMode::Out, "total", "bigint"),
        ];
        assert_eq!(
            call_sql(ObjectKind::Procedure, "public", "start_job", &params),
            "CALL \"public\".\"start_job\"(/* job_id integer */, /* INOUT note text */, \
             NULL /* OUT total bigint */);"
        );
    }

    #[test]
    fn a_function_leaves_outputs_out() {
        let params = [
            param(ParamMode::In, "", "integer"),
            param(ParamMode::Variadic, "rest", "text[]"),
            param(ParamMode::Out, "result", "integer"),
        ];
        assert_eq!(
            call_sql(ObjectKind::Function, "public", "f", &params),
            "SELECT \"public\".\"f\"(/* integer */, /* VARIADIC rest text[] */);"
        );
    }

    #[test]
    fn a_routine_without_parameters_gets_empty_parentheses() {
        assert_eq!(
            call_sql(ObjectKind::Procedure, "s", "p", &[]),
            "CALL \"s\".\"p\"();"
        );
    }
}
