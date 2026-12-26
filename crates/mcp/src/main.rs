//! `tuplebase-mcp`: MCP server over stdio that lets AI agents use the connections
//! saved by the TupleBase app. Read-only unless `TUPLEBASE_MCP_ALLOW_WRITES=1` and
//! the connection itself is not read-only.

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::stdio;
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tuplebase_core::app_status;
use tuplebase_core::config::{self, Adapter, Config, Connection};
use tuplebase_core::db::{Db, ExecOptions, TableInfo};
use tuplebase_core::mcp_status::Heartbeat;
use tuplebase_core::mongo_shell::{AggregateRequest, FindRequest};
use tuplebase_core::schema_map::{
    MapRelation, MapTable, RelationSource, SchemaMapStore, SchemaMapUpdate, TableRef, UpdateMode,
    UpdatedBy,
};

const DEFAULT_MAX_ROWS: usize = 200;

#[derive(Deserialize, JsonSchema)]
struct ConnectionArgs {
    /// Connection name, as returned by list_connections.
    connection: String,
}

#[derive(Deserialize, JsonSchema)]
struct DescribeArgs {
    /// Connection name, as returned by list_connections.
    connection: String,
    /// Table name; on MongoDB and DocumentDB, the collection.
    table: String,
    /// Schema; defaults to `public` (PostgreSQL, Redshift) or the connection's database
    /// (MySQL, MariaDB, and MongoDB/DocumentDB, where it is the database). Unused on
    /// SQLite and DynamoDB.
    schema: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct QueryArgs {
    /// Connection name, as returned by list_connections.
    connection: String,
    /// One statement in the connection's query_language (see list_connections): SQL,
    /// a Mongo shell command such as `db.users.find({active: true})`, or PartiQL such
    /// as `SELECT * FROM "Orders" WHERE pk = 'a'`.
    sql: String,
}

#[derive(Deserialize, JsonSchema)]
struct FindArgs {
    /// Connection name, as returned by list_connections (MongoDB or DocumentDB).
    connection: String,
    /// Database; defaults to the connection's own.
    database: Option<String>,
    /// Collection name.
    collection: String,
    /// Query filter as a JSON object, e.g. {"age": {"$gte": 30}}. Use {"$oid": "..."}
    /// for an ObjectId, {"$date": "2024-01-31T00:00:00Z"} for a date, and
    /// {"$numberLong": "..."} / {"$numberDecimal": "..."} for those numbers.
    filter: Option<serde_json::Value>,
    /// Fields to return as a JSON object, e.g. {"name": 1, "_id": 0}.
    projection: Option<serde_json::Value>,
    /// Sort order as a JSON object, e.g. {"created_at": -1}.
    sort: Option<serde_json::Value>,
    /// Most documents to return, from 1 up; the server's row cap also applies.
    limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
struct AggregateArgs {
    /// Connection name, as returned by list_connections (MongoDB or DocumentDB).
    connection: String,
    /// Database; defaults to the connection's own.
    database: Option<String>,
    /// Collection name.
    collection: String,
    /// Aggregation pipeline: a JSON array of stage objects with one key each, e.g.
    /// [{"$match": {"active": true}}, {"$group": {"_id": "$country", "n": {"$sum": 1}}}].
    /// Stages that write ($out, $merge) or run JavaScript are refused.
    pipeline: serde_json::Value,
}

#[derive(Deserialize, JsonSchema)]
struct RelationshipsArgs {
    /// Connection name, as returned by list_connections.
    connection: String,
    /// Optional schema filter: only relationships touching this schema.
    schema: Option<String>,
    /// Optional table filter: only relationships touching this table (incoming or outgoing).
    table: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct MapTableSpec {
    /// Table or collection name.
    table: String,
    /// Schema or database name; resolved automatically from list_tables when omitted.
    schema: Option<String>,
    /// Short 1-line explanation of this table's role in the model, shown on the card.
    note: Option<String>,
    /// Column names to highlight on the card (such as key join or domain columns).
    highlight_columns: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
struct InferredRelationSpec {
    /// Source (child/referencing) table name.
    from_table: String,
    /// Source schema; resolved automatically when omitted.
    from_schema: Option<String>,
    /// Source column or field name (e.g. `member_id`).
    from_column: String,
    /// Target (parent/referenced) table name.
    to_table: String,
    /// Target schema; resolved automatically when omitted.
    to_schema: Option<String>,
    /// Target column or field name (e.g. `id`).
    to_column: String,
    /// Short relationship label shown on the edge (e.g. "belongs to", "has many").
    label: Option<String>,
    /// Cardinality such as "N:1", "1:1", "1:N" or "N:M".
    cardinality: Option<String>,
    /// Short explanation of why these tables relate, shown on hover.
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ShowSchemaMapArgs {
    /// Connection name, as returned by list_connections.
    connection: String,
    /// Tables (or collections) to place on the visual schema map (or remove in "remove" mode).
    tables: Vec<MapTableSpec>,
    /// Optional short title shown above the diagram (e.g. "Member & Billing Model").
    title: Option<String>,
    /// Optional 1-2 sentence overview of the mapped model.
    summary: Option<String>,
    /// Optional central table name (or "schema.table") to center and accent in the layout.
    focus: Option<String>,
    /// Optional logical or inferred relationships (drawn as dashed lines) for tables without
    /// database foreign keys or on NoSQL engines.
    inferred_relationships: Option<Vec<InferredRelationSpec>>,
    /// How to combine with the current map: "replace" (default), "add", or "remove".
    mode: Option<String>,
    /// Whether to automatically include real database foreign keys between the mapped tables.
    /// Defaults to true.
    include_foreign_keys: Option<bool>,
}

#[derive(Clone)]
struct Server {
    db: Arc<Db>,
    allow_writes: bool,
    max_rows: usize,
    tool_router: ToolRouter<Self>,
}

type ToolResult = Result<CallToolResult, McpError>;

/// Tool failures go back to the agent as error results, not protocol errors.
fn reply(result: anyhow::Result<serde_json::Value>) -> ToolResult {
    Ok(match result {
        Ok(value) => CallToolResult::success(vec![ContentBlock::json(value)?]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
    })
}

/// What list_connections says about one connection. `server_read_only` is what an open
/// connection found; `None` (null) when unknown, such as before the first query.
fn connection_entry(
    c: &Connection,
    allow_writes: bool,
    server_read_only: Option<bool>,
) -> serde_json::Value {
    json!({
        "name": c.name,
        "folder": c.folder,
        "adapter": c.adapter,
        "family": c.adapter.family().name(),
        "query_language": c.adapter.query_language(),
        "host": c.host,
        "port": c.port,
        "database": c.database,
        "via_ssh": c.ssh.is_some(),
        "writable": allow_writes && !c.readonly,
        "server_read_only": server_read_only,
    })
}

/// Reloads the config on every call so connections edited in the app show up.
fn find_connection(name: &str) -> anyhow::Result<Connection> {
    Config::load()?
        .find(name)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no connection named \"{name}\"; call list_connections"))
}

/// Resolves a `(schema, table)` reference against the database's known tables, preferring
/// an exact schema match, then the engine's default schema, then a unique table-name match.
fn resolve_table(
    conn: &Connection,
    known: &[TableInfo],
    schema: Option<&str>,
    table: &str,
) -> Option<TableRef> {
    if let Some(schema) = schema {
        if let Some(found) = known
            .iter()
            .find(|t| t.schema.eq_ignore_ascii_case(schema) && t.name.eq_ignore_ascii_case(table))
        {
            return Some(TableRef::new(found.schema.clone(), found.name.clone()));
        }
        return None;
    }
    if let Some((s, name)) = table.split_once('.') {
        return resolve_table(conn, known, Some(s), name);
    }
    let default_schema = match conn.adapter {
        Adapter::Postgres | Adapter::Redshift => "public",
        Adapter::Sqlite => "main",
        Adapter::Mysql | Adapter::Mariadb | Adapter::Mongodb | Adapter::Documentdb => {
            conn.database.as_str()
        }
        Adapter::Dynamodb => "",
    };
    let matches: Vec<&TableInfo> = known
        .iter()
        .filter(|t| t.name.eq_ignore_ascii_case(table))
        .collect();
    if matches.len() == 1 {
        let found = matches[0];
        return Some(TableRef::new(found.schema.clone(), found.name.clone()));
    }
    if let Some(found) = matches
        .iter()
        .find(|t| t.schema.eq_ignore_ascii_case(default_schema))
    {
        return Some(TableRef::new(found.schema.clone(), found.name.clone()));
    }
    matches
        .first()
        .map(|found| TableRef::new(found.schema.clone(), found.name.clone()))
}

fn parse_update_mode(mode: Option<&str>) -> anyhow::Result<UpdateMode> {
    match mode.map(str::trim).unwrap_or("replace") {
        "" | "replace" => Ok(UpdateMode::Replace),
        "add" => Ok(UpdateMode::Add),
        "remove" => Ok(UpdateMode::Remove),
        other => anyhow::bail!("unknown mode \"{other}\": use \"replace\", \"add\" or \"remove\""),
    }
}

#[tool_router]
impl Server {
    fn new(allow_writes: bool, max_rows: usize) -> Self {
        Self {
            db: Arc::new(Db::new()),
            allow_writes,
            max_rows,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "List the saved database connections: each one's family (sql, document \
                       or key-value), query_language (sql, mongo-shell or partiql), whether \
                       agents may write to it, and server_read_only: whether the server \
                       itself refuses writes from it (true/false once a MongoDB or DocumentDB \
                       connection has been used, null when unknown)."
    )]
    async fn list_connections(&self) -> ToolResult {
        reply(
            async {
                let config = Config::load()?;
                let mut list = Vec::with_capacity(config.connections.len());
                for c in &config.connections {
                    let server_read_only = self.db.known_server_read_only(c).await;
                    list.push(connection_entry(c, self.allow_writes, server_read_only));
                }
                Ok(json!(list))
            }
            .await,
        )
    }

    #[tool(
        description = "List the connections the user has open in the TupleBase app right now. \
                       These are the ones the user is working on."
    )]
    async fn list_open_connections(&self) -> ToolResult {
        reply(app_status::open_connections().map(|open| {
            json!({
                "app_running": open.is_some(),
                "open": open.unwrap_or_default(),
            })
        }))
    }

    #[tool(
        description = "List the tables and views of a connection: tables and views (SQL), \
                       collections and views per database (MongoDB, DocumentDB), or tables \
                       and their indexes (DynamoDB)."
    )]
    async fn list_tables(&self, Parameters(args): Parameters<ConnectionArgs>) -> ToolResult {
        reply(
            async {
                let conn = find_connection(&args.connection)?;
                Ok(json!(self.db.list_tables(&conn).await?))
            }
            .await,
        )
    }

    #[tool(
        description = "Describe the columns of a table: name, data type, nullable. On MongoDB \
                       and DocumentDB, the fields seen in a sample of the collection's \
                       documents; on DynamoDB, the keys and the attributes of a sample of items."
    )]
    async fn describe_table(&self, Parameters(args): Parameters<DescribeArgs>) -> ToolResult {
        reply(
            async {
                let conn = find_connection(&args.connection)?;
                let columns = self
                    .db
                    .describe_table(&conn, args.schema.as_deref(), &args.table)
                    .await?;
                Ok(json!(columns))
            }
            .await,
        )
    }

    #[tool(
        description = "List foreign keys and primary keys of a SQL connection, optionally \
                       filtered to a specific schema or table. Fast catalog lookup for \
                       understanding table relationships."
    )]
    async fn list_relationships(
        &self,
        Parameters(args): Parameters<RelationshipsArgs>,
    ) -> ToolResult {
        reply(
            async {
                let conn = find_connection(&args.connection)?;
                let mut rels = self.db.list_relationships(&conn).await?;
                if let Some(schema) = args.schema.as_deref() {
                    rels.foreign_keys.retain(|fk| {
                        fk.from_schema.eq_ignore_ascii_case(schema)
                            || fk.to_schema.eq_ignore_ascii_case(schema)
                    });
                    rels.primary_keys
                        .retain(|pk| pk.schema.eq_ignore_ascii_case(schema));
                }
                if let Some(table) = args.table.as_deref() {
                    rels.foreign_keys.retain(|fk| {
                        fk.from_table.eq_ignore_ascii_case(table)
                            || fk.to_table.eq_ignore_ascii_case(table)
                    });
                    rels.primary_keys
                        .retain(|pk| pk.table.eq_ignore_ascii_case(table));
                }
                Ok(json!(rels))
            }
            .await,
        )
    }

    #[tool(
        description = "Read the tables and relationships currently displayed on the visual \
                       Schema Map for a connection in TupleBase (including manual edits made \
                       by the user)."
    )]
    async fn get_schema_map(&self, Parameters(args): Parameters<ConnectionArgs>) -> ToolResult {
        reply(
            async {
                let conn = find_connection(&args.connection)?;
                let store = SchemaMapStore::load()?;
                let map = store.maps.get(&conn.name).cloned().unwrap_or_default();
                Ok(json!({
                    "connection": conn.name,
                    "map": map,
                }))
            }
            .await,
        )
    }

    #[tool(
        description = "Display or update the interactive visual Schema Map in the TupleBase \
                       app for a connection. Automatically includes real database foreign \
                       keys (solid lines) between the mapped tables and supports optional \
                       inferred_relationships (dashed lines), per-table notes, highlighted \
                       columns, and a focus table. Works live when TupleBase is open."
    )]
    async fn show_schema_map(&self, Parameters(args): Parameters<ShowSchemaMapArgs>) -> ToolResult {
        reply(
            async {
                let conn = find_connection(&args.connection)?;
                let mode = parse_update_mode(args.mode.as_deref())?;
                let include_fks = args.include_foreign_keys.unwrap_or(true);
                let known_tables = self.db.list_tables(&conn).await?;

                let mut resolved_tables = Vec::new();
                let mut missing_tables = Vec::new();
                for spec in args.tables {
                    if let Some(tref) =
                        resolve_table(&conn, &known_tables, spec.schema.as_deref(), &spec.table)
                    {
                        resolved_tables.push(MapTable {
                            schema: tref.schema,
                            table: tref.table,
                            note: spec.note,
                            highlight_columns: spec.highlight_columns.unwrap_or_default(),
                            x: None,
                            y: None,
                        });
                    } else {
                        missing_tables.push(match spec.schema {
                            Some(s) => format!("{s}.{}", spec.table),
                            None => spec.table,
                        });
                    }
                }

                let focus = args
                    .focus
                    .as_deref()
                    .and_then(|f| resolve_table(&conn, &known_tables, None, f));

                let mut relations = Vec::new();
                for inf in args.inferred_relationships.unwrap_or_default() {
                    let from = resolve_table(
                        &conn,
                        &known_tables,
                        inf.from_schema.as_deref(),
                        &inf.from_table,
                    );
                    let to = resolve_table(
                        &conn,
                        &known_tables,
                        inf.to_schema.as_deref(),
                        &inf.to_table,
                    );
                    if let (Some(from), Some(to)) = (from, to) {
                        relations.push(MapRelation {
                            from_schema: from.schema,
                            from_table: from.table,
                            from_column: inf.from_column,
                            to_schema: to.schema,
                            to_table: to.table,
                            to_column: inf.to_column,
                            source: RelationSource::Inferred,
                            name: None,
                            label: inf.label,
                            cardinality: inf.cardinality,
                            note: inf.note,
                        });
                    }
                }

                let db_fks = if include_fks && mode != UpdateMode::Remove {
                    self.db
                        .list_relationships(&conn)
                        .await
                        .map(|r| r.foreign_keys)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };

                let (updated, ()) = SchemaMapStore::update_connection(&conn.name, |map| {
                    map.apply_update(SchemaMapUpdate {
                        mode,
                        title: args.title,
                        summary: args.summary,
                        focus,
                        tables: resolved_tables,
                        relations,
                        updated_by: UpdatedBy::Agent,
                    });
                    if !db_fks.is_empty() {
                        let present = map.table_keys();
                        let fk_rels = db_fks
                            .into_iter()
                            .filter(|fk| {
                                present.contains(&TableRef::new(
                                    fk.from_schema.clone(),
                                    fk.from_table.clone(),
                                )) && present.contains(&TableRef::new(
                                    fk.to_schema.clone(),
                                    fk.to_table.clone(),
                                ))
                            })
                            .map(|fk| MapRelation {
                                from_schema: fk.from_schema,
                                from_table: fk.from_table,
                                from_column: fk.from_column,
                                to_schema: fk.to_schema,
                                to_table: fk.to_table,
                                to_column: fk.to_column,
                                source: RelationSource::ForeignKey,
                                name: Some(fk.name),
                                label: None,
                                cardinality: Some("N:1".to_owned()),
                                note: None,
                            })
                            .collect();
                        map.merge_relations(fk_rels);
                    }
                })?;

                let open = app_status::open_connections().ok().flatten();
                let app_running = open.is_some();
                let app_has_connection_open = open
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|name| name == &conn.name));
                let fk_count = updated
                    .relations
                    .iter()
                    .filter(|r| r.source == RelationSource::ForeignKey)
                    .count();
                let inferred_count = updated
                    .relations
                    .iter()
                    .filter(|r| r.source == RelationSource::Inferred)
                    .count();

                Ok(json!({
                    "connection": conn.name,
                    "app_running": app_running,
                    "app_has_connection_open": app_has_connection_open,
                    "revision": updated.revision,
                    "mapped_tables": updated
                        .tables
                        .iter()
                        .map(|t| format!("{}.{}", t.schema, t.table))
                        .collect::<Vec<_>>(),
                    "foreign_keys_count": fk_count,
                    "inferred_relationships_count": inferred_count,
                    "missing_tables": missing_tables,
                }))
            }
            .await,
        )
    }

    #[tool(
        description = "Run one statement in the connection's query_language: SQL (columns and \
                       rows), a Mongo shell command such as db.users.find({...}) on MongoDB \
                       and DocumentDB, or PartiQL on DynamoDB (documents). Row count capped. \
                       Read-only unless the connection is writable (see list_connections)."
    )]
    async fn run_query(&self, Parameters(args): Parameters<QueryArgs>) -> ToolResult {
        reply(
            async {
                let conn = find_connection(&args.connection)?;
                let opts = ExecOptions {
                    read_only: !self.allow_writes,
                    max_rows: self.max_rows,
                };
                Ok(json!(
                    self.db.execute(&conn, &args.sql, opts).await?.for_agent()
                ))
            }
            .await,
        )
    }

    #[tool(
        description = "MongoDB and DocumentDB only: find documents in a collection, with the \
                       filter, projection and sort as JSON objects instead of shell syntax. \
                       Always read-only, even on a writable connection."
    )]
    async fn find(&self, Parameters(args): Parameters<FindArgs>) -> ToolResult {
        reply(
            async {
                let conn = find_connection(&args.connection)?;
                let request = FindRequest {
                    database: args.database,
                    collection: args.collection,
                    filter: args.filter,
                    projection: args.projection,
                    sort: args.sort,
                    limit: args.limit,
                };
                let result = self.db.mongo_find(&conn, &request, self.max_rows).await?;
                Ok(json!(result.for_agent()))
            }
            .await,
        )
    }

    #[tool(
        description = "MongoDB and DocumentDB only: run an aggregation pipeline, given as a \
                       JSON array of stages, on a collection. Always read-only, even on a \
                       writable connection: $out, $merge and JavaScript are refused."
    )]
    async fn aggregate(&self, Parameters(args): Parameters<AggregateArgs>) -> ToolResult {
        reply(
            async {
                let conn = find_connection(&args.connection)?;
                let request = AggregateRequest {
                    database: args.database,
                    collection: args.collection,
                    pipeline: args.pipeline,
                };
                let result = self
                    .db
                    .mongo_aggregate(&conn, &request, self.max_rows)
                    .await?;
                Ok(json!(result.for_agent()))
            }
            .await,
        )
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("tuplebase", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

const INSTRUCTIONS: &str = "Query and visually explore the user's databases saved in TupleBase. \
    Start with list_connections, then list_tables / list_relationships / describe_table, then \
    run_query. When the user means the database they are working on, list_open_connections says \
    which ones are open in the app. When the user asks to explore, explain or visualize a data \
    model or relationships around a topic or table, inspect tables and foreign keys first (and \
    columns when FKs are missing), then call show_schema_map to render a clean interactive diagram \
    live in the TupleBase app with a short title, summary, focus table, brief per-table notes, \
    and inferred_relationships where database FKs are absent. Call get_schema_map to see what is \
    already on the user's canvas. Write run_query in the connection's query_language: SQL for SQL \
    engines, a Mongo shell command (db.<collection>.find(...), .aggregate([...]), countDocuments, \
    distinct) for MongoDB and DocumentDB, PartiQL (one SELECT) for DynamoDB. On MongoDB and \
    DocumentDB, find and aggregate take JSON arguments instead of shell syntax and are always \
    read-only. Connections are read-only unless list_connections says writable.";

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let allow_writes = env_flag("TUPLEBASE_MCP_ALLOW_WRITES");
    let max_rows = std::env::var("TUPLEBASE_MCP_MAX_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MAX_ROWS);
    // stdout carries the protocol; logs go to stderr.
    eprintln!(
        "[tuplebase-mcp] ready: config {} ({})",
        config::config_path()?.display(),
        if allow_writes {
            "writes allowed"
        } else {
            "read-only"
        }
    );
    // Best effort: the app's status icon matters less than serving the agent.
    let heartbeat = Heartbeat::start().ok();
    let service = Server::new(allow_writes, max_rows).serve(stdio()).await?;
    // The agent has introduced itself by now, so the app can say who is connected.
    if let (Some(heartbeat), Some(agent)) = (&heartbeat, service.peer_info()) {
        let info = &agent.client_info;
        let _ = heartbeat.set_client(info.title.as_deref().unwrap_or(&info.name));
    }
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuplebase_core::config::Adapter;

    fn connection(name: &str, adapter: Adapter) -> Connection {
        serde_json::from_value(json!({
            "name": name,
            "adapter": adapter,
            // Nothing listens here: a tool that tried to connect would fail differently.
            "host": "127.0.0.1",
            "port": 9,
            "user": "u",
        }))
        .unwrap()
    }

    /// Points the config at a file of one connection per engine, once per test binary.
    fn use_test_config() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let dir =
                std::env::temp_dir().join(format!("tuplebase-mcp-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            // SAFETY: set once, before any test reads it; only std::env reads it, and no C
            // code does.
            unsafe { std::env::set_var(config::CONFIG_DIR_ENV, &dir) };
            let config = Config {
                connections: Adapter::ALL
                    .iter()
                    .map(|&adapter| connection(&format!("{adapter:?}"), adapter))
                    .collect(),
                ..Default::default()
            };
            config.save().unwrap();
        });
    }

    fn json_of(result: &CallToolResult) -> serde_json::Value {
        serde_json::to_value(result).unwrap()
    }

    fn error_text(result: &CallToolResult) -> String {
        let value = json_of(result);
        assert_eq!(value["isError"], json!(true), "{value}");
        value["content"][0]["text"].as_str().unwrap().to_owned()
    }

    #[test]
    fn list_connections_names_each_family_and_language() {
        let expected = [
            (Adapter::Postgres, "sql", "sql"),
            (Adapter::Mysql, "sql", "sql"),
            (Adapter::Mariadb, "sql", "sql"),
            (Adapter::Sqlite, "sql", "sql"),
            (Adapter::Redshift, "sql", "sql"),
            (Adapter::Mongodb, "document", "mongo-shell"),
            (Adapter::Documentdb, "document", "mongo-shell"),
            (Adapter::Dynamodb, "key-value", "partiql"),
        ];
        assert_eq!(expected.len(), Adapter::ALL.len());
        for (adapter, family, language) in expected {
            let entry = connection_entry(&connection("c", adapter), false, None);
            assert_eq!(entry["family"], json!(family), "{adapter:?}");
            assert_eq!(entry["query_language"], json!(language), "{adapter:?}");
            assert_eq!(entry["server_read_only"], json!(null));
            assert_eq!(entry["writable"], json!(false));
        }
        let mut readonly = connection("c", Adapter::Mongodb);
        let entry = connection_entry(&readonly, true, Some(true));
        assert_eq!(entry["writable"], json!(true));
        assert_eq!(entry["server_read_only"], json!(true));
        readonly.readonly = true;
        assert_eq!(
            connection_entry(&readonly, true, Some(false))["writable"],
            json!(false)
        );
    }

    #[tokio::test]
    async fn list_connections_reports_unknown_server_read_only_without_connecting() {
        use_test_config();
        let server = Server::new(false, 10);
        let value = json_of(&server.list_connections().await.unwrap());
        let list = &value["structuredContent"];
        let list = if list.is_array() {
            list.clone()
        } else {
            serde_json::from_str(value["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let mongo = list
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "Mongodb")
            .unwrap();
        assert_eq!(mongo["family"], json!("document"));
        assert_eq!(mongo["server_read_only"], json!(null));
        assert!(server.db.open_connections().await.is_empty());
    }

    #[tokio::test]
    async fn find_and_aggregate_are_errors_on_other_engines() {
        use_test_config();
        let server = Server::new(true, 10);
        for adapter in Adapter::ALL {
            if adapter.family() == tuplebase_core::config::Family::Document {
                continue;
            }
            let find = server
                .find(Parameters(FindArgs {
                    connection: format!("{adapter:?}"),
                    database: None,
                    collection: "users".into(),
                    filter: None,
                    projection: None,
                    sort: None,
                    limit: None,
                }))
                .await
                .unwrap();
            let text = error_text(&find);
            assert!(text.contains("only on MongoDB and DocumentDB"), "{text}");
            assert!(text.contains("run_query"), "{text}");
            let aggregate = server
                .aggregate(Parameters(AggregateArgs {
                    connection: format!("{adapter:?}"),
                    database: None,
                    collection: "users".into(),
                    pipeline: json!([]),
                }))
                .await
                .unwrap();
            assert!(error_text(&aggregate).contains("only on MongoDB and DocumentDB"));
        }
        assert!(server.db.open_connections().await.is_empty());
    }

    #[tokio::test]
    async fn find_and_aggregate_refuse_writes_even_when_writes_are_allowed() {
        use_test_config();
        let server = Server::new(true, 10);
        let aggregate = server
            .aggregate(Parameters(AggregateArgs {
                connection: "Mongodb".into(),
                database: None,
                collection: "users".into(),
                pipeline: json!([{"$out": "copy"}]),
            }))
            .await
            .unwrap();
        assert!(error_text(&aggregate).starts_with("read-only"));
        let find = server
            .find(Parameters(FindArgs {
                connection: "Documentdb".into(),
                database: None,
                collection: "users".into(),
                filter: Some(json!({"$where": "true"})),
                projection: None,
                sort: None,
                limit: None,
            }))
            .await
            .unwrap();
        assert!(error_text(&find).starts_with("read-only"));
        assert!(server.db.open_connections().await.is_empty());
    }

    #[test]
    fn the_instructions_name_each_language() {
        for word in [
            "SQL",
            "Mongo shell",
            "PartiQL",
            "find",
            "aggregate",
            "read-only",
            "show_schema_map",
            "list_relationships",
        ] {
            assert!(INSTRUCTIONS.contains(word), "{word}");
        }
    }

    #[test]
    fn resolve_table_prefers_explicit_or_default_schema_and_parses_qualified_names() {
        let conn = connection("pg", Adapter::Postgres);
        let known = vec![
            TableInfo {
                schema: "public".into(),
                name: "members".into(),
                kind: "BASE TABLE".into(),
            },
            TableInfo {
                schema: "billing".into(),
                name: "members".into(),
                kind: "BASE TABLE".into(),
            },
            TableInfo {
                schema: "billing".into(),
                name: "invoices".into(),
                kind: "BASE TABLE".into(),
            },
        ];
        assert_eq!(
            resolve_table(&conn, &known, None, "members"),
            Some(TableRef::new("public", "members"))
        );
        assert_eq!(
            resolve_table(&conn, &known, Some("billing"), "members"),
            Some(TableRef::new("billing", "members"))
        );
        assert_eq!(
            resolve_table(&conn, &known, None, "billing.members"),
            Some(TableRef::new("billing", "members"))
        );
        assert_eq!(
            resolve_table(&conn, &known, None, "invoices"),
            Some(TableRef::new("billing", "invoices"))
        );
        assert_eq!(resolve_table(&conn, &known, None, "missing"), None);
    }

    #[test]
    fn parse_update_mode_accepts_known_modes_and_rejects_others() {
        assert_eq!(parse_update_mode(None).unwrap(), UpdateMode::Replace);
        assert_eq!(
            parse_update_mode(Some("replace")).unwrap(),
            UpdateMode::Replace
        );
        assert_eq!(parse_update_mode(Some("add")).unwrap(), UpdateMode::Add);
        assert_eq!(
            parse_update_mode(Some("remove")).unwrap(),
            UpdateMode::Remove
        );
        assert!(parse_update_mode(Some("merge")).is_err());
    }
}
