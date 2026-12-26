//! SQLite: connecting, with a pool of its own for read-only work, its catalog queries,
//! object sources and value decoding. SQLite has no
//! functions or procedures to call.

use std::collections::HashMap;
use std::ffi::CStr;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use libsqlite3_sys::{
    SQLITE_OK, sqlite3_errmsg, sqlite3_finalize, sqlite3_get_autocommit, sqlite3_prepare_v2,
};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool, SqliteRow};
use sqlx::{Executor, Row, TypeInfo, ValueRef};

use super::connect::pool_options;
use super::decode::{bytes, decode_first, fallback, float, type_name_or_return};
use super::{
    Dialect, ForeignKey, ObjectInfo, ObjectKind, PrimaryKey, SchemaRelations, Source, objects,
    unsupported,
};
use crate::config::Connection;
use crate::ssh;

/// Each query returns schema, name and detail.
const OBJECTS: &[(ObjectKind, &str)] = &[
    (
        ObjectKind::Trigger,
        "SELECT 'main', name, 'on ' || tbl_name FROM sqlite_master \
         WHERE type = 'trigger' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    ),
    (
        ObjectKind::Index,
        "SELECT 'main', name, 'on ' || tbl_name FROM sqlite_master \
         WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    ),
];

/// SQLite has no read-only transactions; this switch makes it refuse writes.
pub(super) const DIALECT: Dialect = Dialect {
    read_only_begin: "PRAGMA query_only = ON",
    read_only_end: "PRAGMA query_only = OFF",
    objects: OBJECTS,
    describe_empty: true,
};

/// Ends any transaction a run left open, so the connection goes back to the pool
/// without one, and without the lock that would keep everyone else from writing.
/// SQLite says whether one is open; `ROLLBACK` without one is an error. Returns whether
/// there was one.
pub(super) async fn end_transaction(
    conn: &mut SqliteConnection,
    _script_left_open: bool,
) -> Result<bool> {
    let open = {
        let mut handle = conn.lock_handle().await?;
        // SAFETY: the locked handle keeps sqlx off the connection until it's dropped.
        unsafe { sqlite3_get_autocommit(handle.as_raw_handle().as_ptr()) == 0 }
    };
    if open {
        conn.execute("ROLLBACK").await?;
    }
    Ok(open)
}

/// Virtual-machine steps between cancellation checks on a SQLite connection.
const CANCEL_CHECK_OPS: i32 = 1000;

/// Interrupts a long-running SQLite statement once `cancelled` turns true. Returning
/// `false` tells sqlx's progress callback to return non-zero, aborting the worker
/// thread's `sqlite3_step` with `SQLITE_INTERRUPT`.
pub(super) async fn install_cancel_handler(
    conn: &mut SqliteConnection,
    cancelled: Arc<AtomicBool>,
) -> Result<()> {
    let mut handle = conn.lock_handle().await?;
    handle.set_progress_handler(CANCEL_CHECK_OPS, move || !cancelled.load(Ordering::Relaxed));
    Ok(())
}

/// Removes the progress handler installed by [`install_cancel_handler`] before a
/// connection returns to the pool.
pub(super) async fn clear_cancel_handler(conn: &mut SqliteConnection) -> Result<()> {
    let mut handle = conn.lock_handle().await?;
    handle.remove_progress_handler();
    Ok(())
}

/// Refuses `sql` unless SQLite reads it as one statement (S2). Given several, sqlx runs
/// them all, one after another, so a second statement that the guard's own splitter
/// misread as part of the first, say inside what it took for a string, would run too,
/// and even a read-only connection can write a file with `VACUUM INTO`. This asks
/// SQLite's own parser, the one sqlx uses to find each statement. Nothing runs.
pub(super) async fn check_one_statement(pool: &SqlitePool, sql: &str) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let mut handle = conn.lock_handle().await?;
    let db = handle.as_raw_handle().as_ptr();
    let mut rest = sql.as_bytes();
    let mut statements = 0;
    while !rest.is_empty() {
        let len = i32::try_from(rest.len()).context("the statement is too long")?;
        let mut statement = ptr::null_mut();
        let mut tail = ptr::null();
        // SAFETY: the locked handle keeps sqlx off the connection until it's dropped, and
        // SQLite reads at most `len` bytes of `rest`, which outlives the call.
        let status =
            unsafe { sqlite3_prepare_v2(db, rest.as_ptr().cast(), len, &mut statement, &mut tail) };
        if status != SQLITE_OK {
            // SAFETY: SQLite returns a message that stays valid until the next call on `db`.
            let message = unsafe { CStr::from_ptr(sqlite3_errmsg(db)) };
            bail!("{}", message.to_string_lossy());
        }
        if !statement.is_null() {
            statements += 1;
            // SAFETY: the statement was just prepared, and nothing else holds it.
            unsafe { sqlite3_finalize(statement) };
        }
        // SQLite points `tail` just past the statement it read, inside `rest`.
        let read = (tail as usize).wrapping_sub(rest.as_ptr() as usize);
        if statements > 1 || read == 0 || read > rest.len() {
            bail!("read-only: run one statement at a time");
        }
        rest = &rest[read..];
    }
    Ok(())
}

pub(super) async fn column_names(pool: &SqlitePool) -> Result<Vec<(String,)>> {
    Ok(sqlx::query_as(
        "SELECT DISTINCT p.name FROM sqlite_master m \
         JOIN pragma_table_info(m.name) p \
         WHERE m.type IN ('table', 'view') ORDER BY 1 LIMIT 5000",
    )
    .fetch_all(pool)
    .await?)
}

/// Schema (always `main`), name and `table_type` of every table and view, named as
/// `information_schema` would.
pub(super) async fn tables(pool: &SqlitePool) -> Result<Vec<(String, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT 'main', name, \
         CASE type WHEN 'view' THEN 'VIEW' ELSE 'BASE TABLE' END \
         FROM sqlite_master \
         WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .fetch_all(pool)
    .await?)
}

/// Name, type and `YES` or `NO` for nullable, of each column. SQLite has one schema per
/// file, so there's none to choose.
pub(super) async fn columns(
    pool: &SqlitePool,
    table: &str,
) -> Result<Vec<(String, String, String)>> {
    let columns: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT name, type, \"notnull\" FROM pragma_table_info(?)")
            .bind(table)
            .fetch_all(pool)
            .await?;
    Ok(columns
        .into_iter()
        .map(|(name, data_type, not_null)| {
            let nullable = if not_null == 0 { "YES" } else { "NO" };
            (name, data_type, nullable.to_owned())
        })
        .collect())
}

/// Foreign keys and primary keys in the `main` schema.
pub(super) async fn relationships(pool: &SqlitePool) -> Result<SchemaRelations> {
    let pk_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.name, ti.name \
         FROM sqlite_master m \
         JOIN pragma_table_info(m.name) ti \
         WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%' AND ti.pk > 0 \
         ORDER BY m.name, ti.pk",
    )
    .fetch_all(pool)
    .await?;

    // Map table -> ordered PK columns so FKs that omit the target column (`REFERENCES t`)
    // resolve cleanly to the referenced table's primary key.
    let mut pks_by_table: HashMap<String, Vec<String>> = HashMap::new();
    let mut primary_keys = Vec::with_capacity(pk_rows.len());
    for (table, column) in pk_rows {
        pks_by_table
            .entry(table.to_lowercase())
            .or_default()
            .push(column.clone());
        primary_keys.push(PrimaryKey {
            schema: "main".to_owned(),
            table,
            column,
        });
    }

    let fk_rows: Vec<(String, i64, i64, String, String, Option<String>)> = sqlx::query_as(
        "SELECT m.name, fk.id, fk.seq, fk.\"from\", fk.\"table\", fk.\"to\" \
         FROM sqlite_master m \
         JOIN pragma_foreign_key_list(m.name) fk \
         WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%' \
         ORDER BY m.name, fk.id, fk.seq",
    )
    .fetch_all(pool)
    .await?;

    let foreign_keys = fk_rows
        .into_iter()
        .map(|(from_table, id, seq, from_column, to_table, to_column)| {
            let to_column = to_column.unwrap_or_else(|| {
                pks_by_table
                    .get(&to_table.to_lowercase())
                    .and_then(|cols| cols.get(seq as usize).or_else(|| cols.first()))
                    .cloned()
                    .unwrap_or_default()
            });
            ForeignKey {
                name: format!("fk_{from_table}_{id}"),
                from_schema: "main".to_owned(),
                from_table,
                from_column,
                to_schema: "main".to_owned(),
                to_table,
                to_column,
            }
        })
        .collect();

    Ok(SchemaRelations {
        foreign_keys,
        primary_keys,
    })
}

pub(super) async fn list_objects(pool: &SqlitePool) -> Vec<ObjectInfo> {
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

/// The statement SQLite keeps in `sqlite_master`, as it was typed.
pub(super) async fn object_definition(pool: &SqlitePool, object: &ObjectInfo) -> Result<Source> {
    let kind = match object.kind {
        ObjectKind::Trigger => "trigger",
        ObjectKind::View => "view",
        ObjectKind::Index => "index",
        kind => return Err(unsupported(kind)),
    };
    Ok(
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type = ? AND name = ?")
            .bind(kind)
            .bind(&object.name)
            .fetch_optional(pool)
            .await?,
    )
}

pub(super) fn value(row: &SqliteRow, i: usize) -> Value {
    let type_name = type_name_or_return!(row, i);
    decode_first!(row, i;
        i64 => |v: i64| json!(v),
        f64 => float,
        String => Value::String,
        Vec<u8> => bytes,
    );
    fallback(row, i, &type_name)
}

/// A SQLite file's pools. SQLite has no read-only transaction, and a statement can turn
/// `PRAGMA query_only` off again, so read-only work (S2) runs on connections SQLite
/// opened read-only: they refuse to write, whatever the statement says.
#[derive(Clone)]
pub(super) struct SqlitePools {
    /// Everything else. Read-only too when the connection is.
    pub(super) main: SqlitePool,
    pub(super) read_only: SqlitePool,
}

impl SqlitePools {
    pub(super) async fn close(&self) {
        self.main.close().await;
        self.read_only.close().await;
    }
}

/// Options to open `conn`'s file, read-only when the connection is.
pub(super) fn options(conn: &Connection) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(ssh::expand_home(&conn.database))
        .read_only(conn.readonly)
}

/// Opens `conn`'s file. A file needs no host, port or password.
pub(super) async fn connect(conn: &Connection) -> Result<SqlitePools> {
    open(options(conn)).await
}

/// What the pools' new connections open with from now on.
pub(super) fn renew(pools: &SqlitePools, conn: &Connection) {
    set_options(pools, options(conn));
}

async fn open(opts: SqliteConnectOptions) -> Result<SqlitePools> {
    Ok(SqlitePools {
        read_only: pool_options().connect_lazy_with(opts.clone().read_only(true)),
        main: pool_options().connect_with(opts).await?,
    })
}

fn set_options(pools: &SqlitePools, opts: SqliteConnectOptions) {
    pools
        .read_only
        .set_connect_options(opts.clone().read_only(true));
    pools.main.set_connect_options(opts);
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::*;

    /// Part of the read-only guard (S2): SQLite's own parser decides how many statements
    /// there are, whatever the guard's splitter made of them.
    #[tokio::test]
    async fn only_one_statement_passes() {
        let pool =
            SqlitePoolOptions::new().connect_lazy_with(SqliteConnectOptions::new().in_memory(true));
        for sql in [
            "SELECT 1",
            "SELECT 1;",
            "SELECT 1; -- note",
            "SELECT 1 /* ; */ ; /* end */",
            "SELECT 1 AS [a;b], 'c;d'",
        ] {
            assert!(check_one_statement(&pool, sql).await.is_ok(), "{sql}");
        }
        for sql in [
            "SELECT 1; SELECT 2",
            "SELECT 1; VACUUM INTO 'copy.sqlite'",
            "SELECT 1 AS [x'] ; PRAGMA query_only = OFF; SELECT 2 AS ['y]",
            "SELECT 1; SELECT * FROM missing",
            "SELECT * FROM missing",
        ] {
            assert!(check_one_statement(&pool, sql).await.is_err(), "{sql}");
        }
        let missing = check_one_statement(&pool, "SELECT * FROM missing").await;
        assert!(missing.unwrap_err().to_string().contains("missing"));
    }

    /// Part of the read-only guard (S2): whatever the statement check lets through, the
    /// read-only pool's connections can't write, also after the options change.
    #[tokio::test]
    async fn sqlite_read_only_work_runs_on_connections_that_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let options = SqliteConnectOptions::new()
            .filename(dir.path().join("app.sqlite"))
            .create_if_missing(true);
        let opened = open(options.clone()).await.unwrap();
        let renewed = open(options.clone()).await.unwrap();
        set_options(&renewed, options);
        opened
            .main
            .execute("CREATE TABLE t (a); INSERT INTO t VALUES (1)")
            .await
            .unwrap();
        for pools in [&opened, &renewed] {
            let write = "PRAGMA query_only = OFF; DELETE FROM t";
            assert!(pools.read_only.execute(write).await.is_err());
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t")
                .fetch_one(&pools.read_only)
                .await
                .unwrap();
            assert_eq!(rows, 1);
        }
    }

    #[tokio::test]
    async fn relationships_reads_primary_keys_foreign_keys_and_self_references() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().in_memory(true))
            .await
            .unwrap();
        pool.execute(
            "CREATE TABLE departments (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE employees (
                 id INTEGER PRIMARY KEY,
                 dept_id INTEGER NOT NULL REFERENCES departments(id),
                 manager_id INTEGER REFERENCES employees
             );
             CREATE TABLE memberships (
                 org_id INTEGER NOT NULL,
                 user_id INTEGER NOT NULL,
                 PRIMARY KEY (org_id, user_id)
             );",
        )
        .await
        .unwrap();

        let rels = relationships(&pool).await.unwrap();
        assert_eq!(
            rels.primary_keys,
            vec![
                PrimaryKey {
                    schema: "main".into(),
                    table: "departments".into(),
                    column: "id".into(),
                },
                PrimaryKey {
                    schema: "main".into(),
                    table: "employees".into(),
                    column: "id".into(),
                },
                PrimaryKey {
                    schema: "main".into(),
                    table: "memberships".into(),
                    column: "org_id".into(),
                },
                PrimaryKey {
                    schema: "main".into(),
                    table: "memberships".into(),
                    column: "user_id".into(),
                },
            ]
        );
        assert_eq!(rels.foreign_keys.len(), 2);
        assert!(rels.foreign_keys.iter().any(|fk| {
            fk.from_table == "employees"
                && fk.from_column == "dept_id"
                && fk.to_table == "departments"
                && fk.to_column == "id"
        }));
        // Omitted target column (`REFERENCES employees`) resolves to `employees.id`.
        assert!(rels.foreign_keys.iter().any(|fk| {
            fk.from_table == "employees"
                && fk.from_column == "manager_id"
                && fk.to_table == "employees"
                && fk.to_column == "id"
        }));
    }
}
