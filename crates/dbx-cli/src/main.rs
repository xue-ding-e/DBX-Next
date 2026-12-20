mod agent_skill;
mod connections;
mod plugins;
mod tools;

use std::{env, path::PathBuf, process::ExitCode, sync::Arc};

use dbx_core::{
    models::connection::{ConnectionConfig, DatabaseType},
    production_safety::{is_production_database, targets_production_database},
    query::QueryExecutionOptions,
    sql::split_sql_statements_for_database,
    sql_risk::{classify_sql_risk_for_database, SqlRisk},
    storage::Storage,
    types::{ColumnInfo, QueryMessage, QueryResult, TableInfo},
};
use dbx_mcp::{
    backend::{BatchStatementResult, DocsSnapshotOptions},
    mongo::{self, MongoSafetyError},
    DbxBackend, LocalBackend, WebBackend,
};
use serde::Serialize;
use serde_json::{json, Map, Value};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DIRECT_QUERY_TYPES: &[&str] =
    &["postgres", "redshift", "mysql", "doris", "starrocks", "manticoresearch", "sqlite", "rqlite", "kwdb", "questdb"];
const BRIDGE_REQUIRED_TYPES: &[&str] = &[
    "cloudflare-d1",
    "redis",
    "mongodb",
    "duckdb",
    "clickhouse",
    "sqlserver",
    "oracle",
    "elasticsearch",
    "easysearch",
    "meilisearch",
    "qdrant",
    "milvus",
    "weaviate",
    "chromadb",
    "etcd",
    "dameng",
    "kingbase",
    "highgo",
    "uxdb",
    "vastbase",
    "goldendb",
    "databend",
    "gaussdb",
    "yashandb",
    "databricks",
    "saphana",
    "teradata",
    "vertica",
    "firebird",
    "exasol",
    "opengauss",
    "oceanbase-oracle",
    "gbase",
    "tdengine",
    "iotdb",
    "h2",
    "snowflake",
    "trino",
    "prestosql",
    "hive",
    "spark",
    "db2",
    "informix",
    "iris",
    "neo4j",
    "nebula",
    "cassandra",
    "bigquery",
    "spanner",
    "kylin",
    "ignite",
    "ignite3",
    "sundb",
    "oscar",
    "xugu",
    "jdbc",
    "access",
    "influxdb",
    "zookeeper",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputFormat {
    Table,
    Json,
    Csv,
}

#[derive(Debug)]
struct Flags {
    args: Vec<String>,
    format: OutputFormat,
    schema: Option<String>,
    database: Option<String>,
    tables: Vec<String>,
    max_tables: Option<usize>,
    max_rows: Option<usize>,
    timeout_ms: Option<u64>,
    file: Option<PathBuf>,
    tool_filter: Option<String>,
    plugin_connection: Option<String>,
    passphrase_file: Option<PathBuf>,
    plan: Option<PathBuf>,
    initialize: bool,
    out: Option<PathBuf>,
    notes: Option<PathBuf>,
    lang: Option<String>,
    skills_dir: Option<PathBuf>,
    allow_writes: bool,
    allow_dangerous: bool,
    single_transaction: bool,
    force: bool,
    yes: bool,
    help: bool,
    version: bool,
}

#[derive(Debug)]
struct CliError {
    code: &'static str,
    message: String,
    tool_result: Option<Value>,
}

impl CliError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), tool_result: None }
    }
}

/// `--notes` names a file explicitly, so a missing one is a typo rather than
/// "no notes yet".
///
/// `load_annotations` deliberately returns `Ok(None)` for a missing file,
/// because the implicit per-connection notes path may legitimately not exist
/// yet. That is the right behaviour there and the wrong behaviour here: without
/// this check, `--notes ./typo.json` produces DBML with every note silently
/// absent and no diagnostic at all, which reads exactly like a database that
/// has no documentation.
fn require_notes_file(path: &std::path::Path) -> Result<(), CliError> {
    if path.exists() {
        return Ok(());
    }
    Err(CliError::new("NOTES_NOT_FOUND", format!("Notes file {} does not exist.", path.display())))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Diagnostics {
    app_data_dir: String,
    db_path: String,
    db_path_exists: bool,
    connections_table_exists: bool,
    connection_row_count: usize,
    load_connections_ok: bool,
    loaded_connection_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    load_connections_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    load_connections_hint: Option<String>,
    bridge_port_file: String,
    bridge_port_file_exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    bridge_url: Option<String>,
    direct_query_types: Vec<&'static str>,
    bridge_required_types: Vec<&'static str>,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(env::args().skip(1).collect()).await {
        Ok(output) => {
            print!("{output}");
            ExitCode::SUCCESS
        }
        Err((error, json_output)) => {
            if json_output {
                let mut value = json!({ "error": { "code": error.code, "message": error.message } });
                if let Some(result) = error.tool_result {
                    value["error"]["result"] = result;
                }
                eprintln!("{}", serde_json::to_string_pretty(&value).unwrap());
            } else {
                eprintln!("Error [{}]: {}", error.code, error.message);
            }
            ExitCode::FAILURE
        }
    }
}

async fn run(argv: Vec<String>) -> Result<String, (CliError, bool)> {
    // Set aws_lc_rs as the process-level default CryptoProvider to prevent a rustls panic
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let wants_json = argv.iter().any(|arg| arg == "--json");
    let flags = parse_flags(&argv).map_err(|error| (error, wants_json))?;
    let json_output = flags.format == OutputFormat::Json;
    if flags.version {
        return Ok(format!("{VERSION}\n"));
    }
    if flags.args.is_empty() || flags.help || flags.args.first().is_some_and(|arg| arg == "help") {
        return Ok(format!("{}\n", usage()));
    }
    validate_agent_only_flags(&flags).map_err(|error| (error, json_output))?;
    if flags.args[0] == "doctor" {
        ensure_arg_count(&flags.args, 1, "dbx doctor").map_err(|error| (error, json_output))?;
        let diagnostics = diagnostics().await;
        return format_diagnostics(&diagnostics, flags.format).map_err(|error| (error, json_output));
    }
    if flags.args[0] == "capabilities" {
        ensure_arg_count(&flags.args, 1, "dbx capabilities").map_err(|error| (error, json_output))?;
        return format_capabilities(flags.format).map_err(|error| (error, json_output));
    }
    if flags.args[0] == "agent" {
        return agent_skill::run(&flags.args, flags.format, flags.skills_dir.as_deref(), flags.force)
            .map_err(|error| (error, json_output));
    }

    // Validate tool arguments before opening a saved profile or starting a
    // plugin. Invalid JSON and unsupported options must fail without dispatch.
    let plugin_command = if flags.args[0] == "plugins" {
        Some(plugins::parse_command(&flags).await.map_err(|error| (error, json_output))?)
    } else {
        None
    };
    let tool_command = if flags.args[0] == "tools" {
        Some(tools::parse_command(&flags).await.map_err(|error| (error, json_output))?)
    } else {
        None
    };

    // This local-only path must run before LocalBackend::open, which hydrates
    // every saved connection. The bridge has its own narrow native transaction.
    if flags.args.first().is_some_and(|arg| arg == "connections")
        && flags.args.get(1).is_some_and(|arg| arg == "import-meatshell")
    {
        return connections::run_meatshell_import(&flags).await.map_err(|error| (error, json_output));
    }

    if flags.args.first().is_some_and(|arg| arg == "connections")
        && flags.args.get(1).is_some_and(|arg| arg == "update-route")
    {
        return connections::run_route_update(&flags).await.map_err(|error| (error, json_output));
    }

    let backend: Arc<dyn DbxBackend> = if let Ok(base_url) = env::var("DBX_WEB_URL") {
        Arc::new(
            WebBackend::new(base_url, env::var("DBX_WEB_PASSWORD").unwrap_or_default())
                .map_err(|message| (CliError::new("CONNECTION_STORE_ERROR", message), json_output))?,
        )
    } else {
        let db_path = dbx_mcp::paths::storage_db_path()
            .map_err(|message| (CliError::new("CONNECTION_STORE_ERROR", message), json_output))?;
        Arc::new(
            LocalBackend::open_for_connection_import(&db_path, flags.initialize)
                .await
                .map_err(|message| (CliError::new("CONNECTION_STORE_ERROR", message), json_output))?,
        )
    };

    let result = if let Some(command) = plugin_command {
        plugins::run(backend.as_ref(), &flags, command).await
    } else if let Some(command) = tool_command {
        tools::run(backend.clone(), &flags, command).await
    } else {
        run_with_backend(backend.as_ref(), flags).await
    };
    // A standalone CLI owns its local sidecars. Web backends leave their
    // shared host untouched through the default no-op shutdown hook.
    backend.shutdown_cli().await;
    result.map_err(|error| (error, json_output))
}

async fn run_with_backend(backend: &dyn DbxBackend, flags: Flags) -> Result<String, CliError> {
    let args = &flags.args;
    if args.first().is_some_and(|arg| arg == "connections") {
        return connections::run(backend, &flags).await;
    }
    if args.first().is_some_and(|arg| arg == "schema") && args.get(1).is_some_and(|arg| arg == "list") {
        ensure_arg_count(args, 3, "dbx schema list")?;
        let connection_name = required(args.get(2), "Connection name is required.")?;
        let connection = find_connection(backend, connection_name).await?;
        let database = selected_database(&connection, flags.database.as_deref());
        let schema = flags.schema.as_deref().unwrap_or("");
        let tables = backend.list_tables(&connection, &database, schema).await.map_err(command_error)?;
        return format_tables(connection_name, flags.schema.as_deref(), &tables, flags.format);
    }
    if args.first().is_some_and(|arg| arg == "schema") && args.get(1).is_some_and(|arg| arg == "describe") {
        ensure_arg_count(args, 4, "dbx schema describe")?;
        let connection_name = required(args.get(2), "Connection name is required.")?;
        let table = required(args.get(3), "Table name is required.")?;
        let connection = find_connection(backend, connection_name).await?;
        let database = selected_database(&connection, flags.database.as_deref());
        let schema = flags.schema.as_deref().unwrap_or("");
        let columns = backend.get_columns(&connection, &database, schema, table).await.map_err(command_error)?;
        return format_columns(connection_name, flags.schema.as_deref(), table, &columns, flags.format);
    }
    if args.first().is_some_and(|arg| arg == "query") {
        return run_query(backend, &flags).await;
    }
    if args.first().is_some_and(|arg| arg == "context") {
        return run_context(backend, &flags).await;
    }
    if args.first().is_some_and(|arg| arg == "dbml") {
        return run_dbml(backend, &flags).await;
    }
    if args.first().is_some_and(|arg| arg == "docs") {
        return run_docs(backend, &flags).await;
    }
    if args.first().is_some_and(|arg| arg == "open") {
        ensure_arg_count(args, 3, "dbx open")?;
        let connection = required(args.get(1), "Connection name is required.")?;
        let table = required(args.get(2), "Table name is required.")?;
        if flags.format == OutputFormat::Csv {
            return Err(CliError::new("INVALID_OPTION", "CSV format is not supported for dbx open."));
        }
        backend
            .bridge_request(
                "/open-table",
                optional_object([
                    ("connection_name", Some(json!(connection))),
                    ("table", Some(json!(table))),
                    ("schema", flags.schema.clone().map(|value| json!(value))),
                    ("database", flags.database.clone().map(|value| json!(value))),
                ]),
            )
            .await
            .map_err(|message| CliError::new("DBX_NOT_RUNNING", message))?;
        if flags.format == OutputFormat::Json {
            return json_string(&optional_object([
                ("opened", Some(json!(true))),
                ("connection", Some(json!(connection))),
                ("table", Some(json!(table))),
                ("schema", flags.schema.clone().map(|value| json!(value))),
                ("database", flags.database.clone().map(|value| json!(value))),
            ]));
        }
        return Ok(format!("Opened {table} in DBX\n"));
    }
    Err(CliError::new("USAGE", usage()))
}

async fn run_query(backend: &dyn DbxBackend, flags: &Flags) -> Result<String, CliError> {
    let args = &flags.args;
    let default_connection = env::var("DBX_CONNECTION").ok().filter(|value| !value.is_empty());
    let uses_default = default_connection.is_some() && args.len() == if flags.file.is_some() { 1 } else { 2 };
    ensure_arg_count(
        args,
        if uses_default {
            if flags.file.is_some() {
                1
            } else {
                2
            }
        } else if flags.file.is_some() {
            2
        } else {
            3
        },
        "dbx query",
    )?;
    let connection_name = if uses_default {
        default_connection.as_deref().unwrap()
    } else {
        required(args.get(1), "Connection name is required.")?
    };
    if flags.file.is_some() && args.get(2).is_some() {
        return Err(CliError::new("INVALID_ARGUMENT", "Provide SQL either inline or with --file, not both."));
    }
    let sql = if let Some(file) = &flags.file {
        tokio::fs::read_to_string(file).await.map_err(|error| CliError::new("ERROR", error.to_string()))?
    } else {
        required(args.get(if uses_default { 1 } else { 2 }), "SQL string or --file is required.")?.to_string()
    };
    let connection = find_connection(backend, connection_name).await?;
    let env_allow_writes = env_flag("DBX_MCP_ALLOW_WRITES");
    let env_allow_dangerous = env_flag("DBX_MCP_ALLOW_DANGEROUS_SQL");
    if flags.allow_dangerous && !flags.allow_writes && !env_allow_writes {
        return Err(CliError::new("INVALID_OPTION", "--allow-dangerous-sql requires --allow-writes."));
    }
    let allow_writes = flags.allow_writes || env_allow_writes;
    let allow_dangerous = flags.allow_dangerous || env_allow_dangerous;
    let database = selected_database(&connection, flags.database.as_deref());
    if connection.db_type == DatabaseType::Redis {
        return Err(CliError::new(
            "REDIS_COMMAND_REQUIRED",
            "Redis connections do not accept SQL through dbx query. Use an MCP Redis command tool or DBX directly.",
        ));
    }
    if connection.db_type == DatabaseType::MongoDb {
        let command = mongo::parse(&sql).map_err(|message| CliError::new("QUERY_ERROR", message))?;
        if let Err(error) = mongo::validate_safety(
            &command,
            allow_writes,
            allow_dangerous,
            is_production_database(&connection, &database),
        ) {
            return Err(match error {
                MongoSafetyError::WritesDisabled => {
                    CliError::new("SQL_BLOCKED", "MongoDB write command is blocked. Pass --allow-writes to allow it.")
                }
                MongoSafetyError::EmptyFilter => CliError::new(
                    "SQL_BLOCKED",
                    "MongoDB update/delete commands require a non-empty filter unless --allow-dangerous-sql is set.",
                ),
                MongoSafetyError::Dangerous => CliError::new(
                    "SQL_BLOCKED",
                    "Dangerous MongoDB command is blocked. Pass --allow-dangerous-sql to allow it.",
                ),
                MongoSafetyError::ProductionWrite => {
                    CliError::new("SQL_BLOCKED", "Writes and DDL are blocked for production databases.")
                }
            });
        }
        let mut result =
            backend.execute_mongo_command(&connection, &database, &command).await.map_err(command_error)?;
        truncate_query_result(&mut result, flags.max_rows);
        return format_query(connection_name, &result, flags.format);
    }
    let risk = classify_sql_risk_for_database(&sql, connection.db_type)
        .map_err(|message| CliError::new("SQL_BLOCKED", message))?;
    if risk == SqlRisk::Transaction
        || risk == SqlRisk::Write && !allow_writes
        || risk == SqlRisk::Ddl && !allow_dangerous
    {
        return Err(CliError::new("SQL_BLOCKED", format!("{risk} statement is blocked.")));
    }
    if risk != SqlRisk::ReadOnly && targets_production_database(&connection, &database, &sql) {
        return Err(CliError::new("SQL_BLOCKED", "Writes and DDL are blocked for production databases."));
    }
    let timeout_secs = flags.timeout_ms.map(|value| value.div_ceil(1000));
    let statements = split_sql_statements_for_database(&sql, connection.db_type);
    if statements.len() > 1 {
        return run_multi_statement(
            backend,
            &connection,
            &database,
            &sql,
            statements.len(),
            flags.max_rows,
            timeout_secs,
            flags.single_transaction,
            connection_name,
            flags.format,
        )
        .await;
    }
    let result = backend
        .execute_query(&connection, &database, &sql, flags.max_rows, timeout_secs)
        .await
        .map_err(command_error)?;
    format_query(connection_name, &result, flags.format)
}

/// Execute a script whose text contains more than one statement.
///
/// `dbx query` previously handed the whole string to [`DbxBackend::execute_query`],
/// which runs only the first statement and discards the rest. The risk
/// classifier, however, already scored **every** statement (`classify_sql_risk`
/// returns the highest risk across the script). That mismatch made a script such
/// as `select 1; insert into t ...` report success while performing only the
/// read, so a caller could believe a migration ran when it did not.
///
/// Multi-statement input is therefore routed here: either all statements run, or
/// the command fails and says which one did.
///
/// With `use_transaction` the whole script also commits atomically, so a failure
/// leaves no partially applied script behind.
#[allow(clippy::too_many_arguments)]
async fn run_multi_statement(
    backend: &dyn DbxBackend,
    connection: &ConnectionConfig,
    database: &str,
    sql: &str,
    statement_count: usize,
    max_rows: Option<usize>,
    timeout_secs: Option<u64>,
    use_transaction: bool,
    connection_name: &str,
    format: OutputFormat,
) -> Result<String, CliError> {
    let results = backend
        .execute_batch(
            connection,
            database,
            None,
            sql,
            QueryExecutionOptions {
                max_rows,
                timeout_secs,
                use_transaction: use_transaction.then_some(true),
                ..Default::default()
            },
        )
        .await
        .map_err(|message| {
            // A transaction-mode batch fails as one unit, so the backend returns a
            // merged error instead of per-statement results. Keep one stable code
            // so callers do not have to special-case the two modes.
            if use_transaction {
                CliError::new("BATCH_FAILED", message)
            } else {
                command_error(message)
            }
        })?;

    if let Some(index) = results.iter().position(|result| result.execution_error) {
        let detail = results[index].error_message.as_deref().unwrap_or("statement failed").trim().to_string();
        return Err(CliError::new(
            "BATCH_FAILED",
            format!(
                "Statement {} of {} failed: {detail}",
                results[index].statement_index.unwrap_or(index) + 1,
                statement_count
            ),
        ));
    }

    format_multi_statement(connection_name, &results, statement_count, use_transaction, format)
}

fn truncate_query_result(result: &mut QueryResult, max_rows: Option<usize>) {
    let Some(max_rows) = max_rows else { return };
    if result.rows.len() > max_rows {
        result.rows.truncate(max_rows);
        result.truncated = true;
    }
}

async fn run_context(backend: &dyn DbxBackend, flags: &Flags) -> Result<String, CliError> {
    let args = &flags.args;
    let default_connection = env::var("DBX_CONNECTION").ok().filter(|value| !value.is_empty());
    let uses_default = default_connection.is_some() && args.len() == 1;
    ensure_arg_count(args, if uses_default { 1 } else { 2 }, "dbx context")?;
    if flags.format == OutputFormat::Csv {
        return Err(CliError::new("INVALID_OPTION", "CSV format is not supported for dbx context."));
    }
    let connection_name = if uses_default {
        default_connection.as_deref().unwrap()
    } else {
        required(args.get(1), "Connection name is required.")?
    };
    let connection = find_connection(backend, connection_name).await?;
    let database = selected_database(&connection, flags.database.as_deref());
    let schema = flags.schema.as_deref().unwrap_or("");
    let all_tables = backend.list_tables(&connection, &database, schema).await.map_err(command_error)?;
    let max_tables = flags.max_tables.unwrap_or(8).clamp(1, 20);
    let requested = !flags.tables.is_empty();
    let selected: Vec<TableInfo> = if !requested {
        all_tables.iter().take(max_tables).cloned().collect()
    } else {
        all_tables
            .iter()
            .filter(|table| flags.tables.iter().any(|name| name.eq_ignore_ascii_case(&table.name)))
            .cloned()
            .collect()
    };
    let truncated = selected.len() > max_tables || (!requested && all_tables.len() > max_tables);
    let selected = selected.into_iter().take(max_tables).collect::<Vec<_>>();
    let mut context_tables = Vec::new();
    for table in selected {
        let columns = backend.get_columns(&connection, &database, schema, &table.name).await.map_err(command_error)?;
        context_tables.push(json!({ "name": table.name, "type": table.table_type, "columns": columns }));
    }
    let payload = json!({
        "connection": connection_name,
        "database": database,
        "schema": schema,
        "truncated": truncated,
        "tables": context_tables,
    });
    if flags.format == OutputFormat::Json {
        return json_string(&payload);
    }
    let mut header = vec![format!("Connection: {connection_name}")];
    if !database.is_empty() {
        header.push(format!("Database: {database}"));
    }
    if !schema.is_empty() {
        header.push(format!("Schema: {schema}"));
    }
    let mut output = format!("{}\n", header.join("\n"));
    for table in payload["tables"].as_array().unwrap() {
        output.push_str(&format!(
            "\n## {}\nType: {}\n",
            table["name"].as_str().unwrap_or_default(),
            table["type"].as_str().unwrap_or_default()
        ));
        for column in table["columns"].as_array().unwrap_or(&Vec::new()) {
            output.push_str(&format!(
                "- {} {} {}{}{}\n",
                column["name"].as_str().unwrap_or_default(),
                column["data_type"].as_str().unwrap_or_default(),
                if column["is_nullable"].as_bool().unwrap_or(false) { "NULL" } else { "NOT NULL" },
                if column["is_primary_key"].as_bool().unwrap_or(false) { " PK" } else { "" },
                column["comment"].as_str().map(|comment| format!(" -- {comment}")).unwrap_or_default()
            ));
        }
    }
    if truncated {
        output.push_str("\nNote: table list was truncated; request specific table names for more context.\n");
    }
    Ok(output)
}

async fn run_dbml(backend: &dyn DbxBackend, flags: &Flags) -> Result<String, CliError> {
    let args = &flags.args;
    let connection_name = required(args.get(1), "Connection name is required.")?;
    let connection = find_connection(backend, connection_name).await?;
    let database = selected_database(&connection, flags.database.as_deref());

    let options = DocsSnapshotOptions {
        schemas: flags.schema.clone().into_iter().collect(),
        tables: flags.tables.clone(),
        project_name: Some(connection.name.clone()),
    };

    let mut snapshot = backend.collect_docs_snapshot(&connection, &database, options).await.map_err(command_error)?;

    if let Some(path) = flags.notes.as_ref() {
        require_notes_file(path)?;
        if let Some(annotations) = dbx_core::docs::annotations::load_annotations(path)
            .map_err(|error| CliError::new("NOTES_INVALID", error))?
        {
            dbx_core::docs::annotations::apply_annotations(&mut snapshot, &annotations, connection.db_type);
        }
    }

    let output = dbx_core::docs::to_dbml(&snapshot);

    for warning in &output.warnings {
        eprintln!("warning: {warning}");
    }

    match flags.out.as_ref() {
        Some(path) => {
            std::fs::write(path, &output.text).map_err(|error| {
                CliError::new("WRITE_FAILED", format!("Failed to write {}: {error}", path.display()))
            })?;
            Ok(format!("Wrote {} bytes to {}", output.text.len(), path.display()))
        }
        None => Ok(output.text),
    }
}

async fn run_docs(backend: &dyn DbxBackend, flags: &Flags) -> Result<String, CliError> {
    let args = &flags.args;
    let connection_name = required(args.get(1), "Connection name is required.")?;
    let connection = find_connection(backend, connection_name).await?;
    let database = selected_database(&connection, flags.database.as_deref());

    let options = DocsSnapshotOptions {
        schemas: flags.schema.clone().into_iter().collect(),
        tables: flags.tables.clone(),
        project_name: Some(connection.name.clone()),
    };

    let mut snapshot = backend.collect_docs_snapshot(&connection, &database, options).await.map_err(command_error)?;

    // Unlike run_dbml, the AnnotationFile is needed AFTER it has been applied:
    // the merge resolves groups into TableGroups and drops the hue the viewer
    // colours with, so the raw file has to travel too.
    //
    // AnnotationFile does not derive Default and `format_version` must be 1,
    // so the empty value is constructed explicitly rather than defaulted.
    let mut annotations = dbx_core::docs::annotations::AnnotationFile {
        format_version: 1,
        project: None,
        groups: Vec::new(),
        tables: std::collections::BTreeMap::new(),
    };
    if let Some(path) = flags.notes.as_ref() {
        require_notes_file(path)?;
        if let Some(loaded) = dbx_core::docs::annotations::load_annotations(path)
            .map_err(|error| CliError::new("NOTES_INVALID", error))?
        {
            dbx_core::docs::annotations::apply_annotations(&mut snapshot, &loaded, connection.db_type);
            annotations = loaded;
        }
    }

    for warning in &snapshot.warnings {
        eprintln!("warning: {warning}");
    }

    let lang = flags.lang.as_deref().unwrap_or("en");
    let html = dbx_core::docs::to_standalone_html(&snapshot, &annotations, lang)
        .map_err(|error| CliError::new("EXPORT_FAILED", error))?;

    match flags.out.as_ref() {
        Some(path) => {
            std::fs::write(path, &html).map_err(|error| {
                CliError::new("WRITE_FAILED", format!("Failed to write {}: {error}", path.display()))
            })?;
            Ok(format!("Wrote {} bytes to {}", html.len(), path.display()))
        }
        None => Ok(html),
    }
}

async fn find_connection(backend: &dyn DbxBackend, name: &str) -> Result<ConnectionConfig, CliError> {
    backend
        .load_connections()
        .await
        .map_err(store_error)?
        .into_iter()
        .find(|connection| connection.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| CliError::new("CONNECTION_NOT_FOUND", format!("Connection \"{name}\" not found.")))
}

fn selected_database(connection: &ConnectionConfig, override_database: Option<&str>) -> String {
    override_database.map(ToOwned::to_owned).or_else(|| connection.database.clone()).unwrap_or_default()
}

fn parse_flags(argv: &[String]) -> Result<Flags, CliError> {
    let mut flags = Flags {
        args: Vec::new(),
        format: OutputFormat::Table,
        schema: None,
        database: None,
        tables: Vec::new(),
        max_tables: None,
        max_rows: None,
        timeout_ms: None,
        file: None,
        tool_filter: None,
        plugin_connection: None,
        passphrase_file: None,
        plan: None,
        initialize: false,
        out: None,
        notes: None,
        lang: None,
        skills_dir: None,
        allow_writes: false,
        allow_dangerous: false,
        single_transaction: false,
        force: false,
        yes: false,
        help: false,
        version: false,
    };
    let mut index = 0;
    while index < argv.len() {
        let arg = &argv[index];
        if arg == "--" {
            flags.args.extend(argv[index + 1..].iter().cloned());
            break;
        }
        match arg.as_str() {
            "--json" => flags.format = OutputFormat::Json,
            "--format" => {
                let value = option_value(argv, &mut index, "--format")?;
                flags.format = match value.as_str() {
                    "table" => OutputFormat::Table,
                    "json" => OutputFormat::Json,
                    "csv" => OutputFormat::Csv,
                    _ => return Err(CliError::new("INVALID_OPTION", "--format must be one of: table, json, csv.")),
                };
            }
            "--help" | "-h" => flags.help = true,
            "--version" | "-V" => flags.version = true,
            "--schema" => flags.schema = Some(option_value(argv, &mut index, "--schema")?),
            "--database" => flags.database = Some(option_value(argv, &mut index, "--database")?),
            "--tables" => {
                flags.tables = option_value(argv, &mut index, "--tables")?
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            }
            "--max-tables" => {
                flags.max_tables =
                    Some(positive_usize(&option_value(argv, &mut index, "--max-tables")?, "--max-tables")?)
            }
            "--limit" => flags.max_rows = Some(positive_usize(&option_value(argv, &mut index, "--limit")?, "--limit")?),
            "--timeout" => {
                flags.timeout_ms = Some(duration_ms(&option_value(argv, &mut index, "--timeout")?, "--timeout")?)
            }
            "--initialize" => flags.initialize = true,
            "--passphrase-file" => {
                flags.passphrase_file = Some(PathBuf::from(option_value(argv, &mut index, "--passphrase-file")?))
            }
            "--plan" => flags.plan = Some(PathBuf::from(option_value(argv, &mut index, "--plan")?)),
            "--file" => flags.file = Some(PathBuf::from(option_value(argv, &mut index, "--file")?)),
            "--filter" => flags.tool_filter = Some(option_value(argv, &mut index, "--filter")?),
            "--connection" => flags.plugin_connection = Some(option_value(argv, &mut index, "--connection")?),
            "--out" => flags.out = Some(PathBuf::from(option_value(argv, &mut index, "--out")?)),
            "--notes" => flags.notes = Some(PathBuf::from(option_value(argv, &mut index, "--notes")?)),
            "--lang" => flags.lang = Some(option_value(argv, &mut index, "--lang")?),
            "--skills-dir" => flags.skills_dir = Some(PathBuf::from(option_value(argv, &mut index, "--skills-dir")?)),
            "--allow-writes" => flags.allow_writes = true,
            "--allow-dangerous" | "--allow-dangerous-sql" => flags.allow_dangerous = true,
            "--single-transaction" => flags.single_transaction = true,
            "--force" => flags.force = true,
            "--yes" => flags.yes = true,
            value if value.starts_with('-') => {
                return Err(CliError::new(
                    "UNKNOWN_OPTION",
                    "Unknown option. Run dbx --help; credentials must not be passed as command-line arguments.",
                ))
            }
            _ => flags.args.push(arg.clone()),
        }
        index += 1;
    }
    Ok(flags)
}

fn option_value(argv: &[String], index: &mut usize, option: &'static str) -> Result<String, CliError> {
    *index += 1;
    argv.get(*index)
        .filter(|value| {
            !value.starts_with('-') || (matches!(option, "--file" | "--passphrase-file") && value.as_str() == "-")
        })
        .cloned()
        .ok_or_else(|| CliError::new("INVALID_OPTION", format!("{option} requires a value.")))
}

fn positive_usize(value: &str, option: &'static str) -> Result<usize, CliError> {
    value
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| CliError::new("INVALID_OPTION", format!("{option} must be a positive integer.")))
}

fn duration_ms(value: &str, option: &'static str) -> Result<u64, CliError> {
    let (number, multiplier) = if let Some(value) = value.strip_suffix("ms") {
        (value, 1)
    } else if let Some(value) = value.strip_suffix('s') {
        (value, 1000)
    } else if let Some(value) = value.strip_suffix('m') {
        (value, 60_000)
    } else {
        (value, 1)
    };
    number
        .parse::<u64>()
        .ok()
        .filter(|amount| *amount > 0)
        .and_then(|amount| amount.checked_mul(multiplier))
        .ok_or_else(|| {
            CliError::new("INVALID_OPTION", format!("{option} must be a positive duration such as 500ms, 10s, or 1m."))
        })
}

fn validate_agent_only_flags(flags: &Flags) -> Result<(), CliError> {
    if flags.plugin_connection.is_some()
        && !(flags.args.first().is_some_and(|arg| arg == "plugins")
            && flags.args.get(1).is_some_and(|arg| arg == "call"))
    {
        return Err(CliError::new("INVALID_OPTION", "--connection is only supported by dbx plugins call."));
    }
    if flags.tool_filter.is_some()
        && !(flags.args.first().is_some_and(|arg| arg == "tools") && flags.args.get(1).is_some_and(|arg| arg == "list"))
    {
        return Err(CliError::new("INVALID_OPTION", "--filter is only supported by dbx tools list."));
    }
    if flags.plan.is_some()
        && !(flags.args.first().is_some_and(|arg| arg == "connections")
            && flags.args.get(1).is_some_and(|arg| matches!(arg.as_str(), "import-meatshell" | "update-route")))
    {
        return Err(CliError::new(
            "INVALID_OPTION",
            "--plan is only supported by connections import-meatshell/update-route.",
        ));
    }
    if (flags.passphrase_file.is_some() || flags.initialize)
        && !(flags.args.first().is_some_and(|arg| arg == "connections")
            && flags.args.get(1).is_some_and(|arg| arg == "import"))
    {
        return Err(CliError::new(
            "INVALID_OPTION",
            "--passphrase-file and --initialize are only supported by connections import.",
        ));
    }
    if flags.yes && !flags.args.first().is_some_and(|arg| arg == "connections") {
        return Err(CliError::new("INVALID_OPTION", "--yes is only supported by dbx connections remove/import."));
    }
    if flags.args.first().is_some_and(|arg| arg == "agent") {
        return Ok(());
    }
    if flags.skills_dir.is_some() {
        return Err(CliError::new("INVALID_OPTION", "--skills-dir is only supported by dbx agent commands."));
    }
    if flags.force {
        return Err(CliError::new("INVALID_OPTION", "--force is only supported by dbx agent setup."));
    }
    if flags.single_transaction && !flags.args.first().is_some_and(|arg| arg == "query") {
        return Err(CliError::new("INVALID_OPTION", "--single-transaction is only supported by dbx query."));
    }
    Ok(())
}

fn ensure_arg_count(args: &[String], count: usize, command: &'static str) -> Result<(), CliError> {
    if args.len() == count {
        Ok(())
    } else {
        Err(CliError::new(
            "INVALID_ARGUMENT",
            format!("{command} expects {} argument(s); received {}.", count - 1, args.len().saturating_sub(1)),
        ))
    }
}

fn required<'a>(value: Option<&'a String>, message: &'static str) -> Result<&'a str, CliError> {
    value.map(String::as_str).filter(|value| !value.is_empty()).ok_or_else(|| CliError::new("ERROR", message))
}

fn env_flag(name: &str) -> bool {
    env::var(name).ok().is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true"))
}

fn store_error(message: String) -> CliError {
    CliError::new("CONNECTION_STORE_ERROR", message)
}
fn command_error(message: String) -> CliError {
    CliError::new("ERROR", message)
}

fn db_type_name(db_type: DatabaseType) -> String {
    serde_json::to_value(db_type)
        .ok()
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| format!("{db_type:?}").to_ascii_lowercase())
}

fn format_connections(connections: &[ConnectionConfig], format: OutputFormat) -> Result<String, CliError> {
    let rows: Vec<Value> = connections
        .iter()
        .map(|connection| {
            optional_object([
                ("id", Some(json!(dbx_core::persistence::connection_management::safe_connection_text(&connection.id)))),
                ("read_only", Some(json!(connection.read_only))),
                (
                    "name",
                    Some(json!(dbx_core::persistence::connection_management::safe_connection_text(&connection.name))),
                ),
                ("type", Some(json!(db_type_name(connection.db_type)))),
                (
                    "host",
                    Some(json!(dbx_core::persistence::connection_management::safe_connection_text(&connection.host))),
                ),
                ("port", Some(json!(connection.port))),
                (
                    "database",
                    connection
                        .database
                        .as_deref()
                        .filter(|value| !value.is_empty())
                        .map(|value| json!(dbx_core::persistence::connection_management::safe_connection_text(value))),
                ),
            ])
        })
        .collect();
    match format {
        OutputFormat::Json => json_string(&json!({ "connections": rows })),
        OutputFormat::Csv => Ok(csv_table(&["id", "name", "type", "host", "port", "database", "read_only"], &rows)),
        OutputFormat::Table => Ok(format!(
            "{}\n",
            markdown_table(
                &["ID", "Name", "Type", "Host", "Port", "Database", "Read only"],
                &rows,
                &["id", "name", "type", "host", "port", "database", "read_only"]
            )
        )),
    }
}

fn format_tables(
    connection: &str,
    schema: Option<&str>,
    tables: &[TableInfo],
    format: OutputFormat,
) -> Result<String, CliError> {
    let rows: Vec<Value> = tables
        .iter()
        .map(|table| optional_object([("name", Some(json!(table.name))), ("type", Some(json!(table.table_type)))]))
        .collect();
    match format {
        OutputFormat::Json => json_string(&optional_object([
            ("connection", Some(json!(connection))),
            ("schema", schema.map(|value| json!(value))),
            ("tables", Some(json!(rows))),
        ])),
        OutputFormat::Csv => Ok(csv_table(&["name", "type"], &rows)),
        OutputFormat::Table => Ok(format!("{}\n", markdown_table(&["Table", "Type"], &rows, &["name", "type"]))),
    }
}

fn format_columns(
    connection: &str,
    schema: Option<&str>,
    table: &str,
    columns: &[ColumnInfo],
    format: OutputFormat,
) -> Result<String, CliError> {
    if format == OutputFormat::Json {
        return json_string(&optional_object([
            ("connection", Some(json!(connection))),
            ("schema", schema.map(|value| json!(value))),
            ("table", Some(json!(table))),
            ("columns", Some(json!(columns))),
        ]));
    }
    let rows: Vec<Value> = columns.iter().map(|column| json!({ "name": column.name, "data_type": column.data_type, "is_nullable": column.is_nullable, "is_primary_key": column.is_primary_key, "column_default": column.column_default, "comment": column.comment, "display_name": if column.is_primary_key { format!("{} (PK)", column.name) } else { column.name.clone() }, "nullable": if column.is_nullable { "YES" } else { "NO" } })).collect();
    if format == OutputFormat::Csv {
        return Ok(csv_table(
            &["name", "data_type", "is_nullable", "is_primary_key", "column_default", "comment"],
            &rows,
        ));
    }
    Ok(format!(
        "{}\n",
        markdown_table(
            &["Column", "Type", "Nullable", "Default", "Comment"],
            &rows,
            &["display_name", "data_type", "nullable", "column_default", "comment"]
        )
    ))
}

fn format_query(connection: &str, result: &QueryResult, format: OutputFormat) -> Result<String, CliError> {
    let rows: Vec<Value> = result
        .rows
        .iter()
        .map(|values| {
            Value::Object(result.columns.iter().cloned().zip(values.iter().cloned()).collect::<Map<String, Value>>())
        })
        .collect();
    let row_count = if result.columns.is_empty() { result.affected_rows } else { result.rows.len() as u64 };
    match format {
        OutputFormat::Json => {
            let mut output =
                json!({ "connection": connection, "columns": result.columns, "rows": rows, "row_count": row_count });
            if !result.messages.is_empty() {
                output["messages"] = json!(result.messages);
            }
            json_string(&output)
        }
        OutputFormat::Csv => Ok(csv_table(&result.columns.iter().map(String::as_str).collect::<Vec<_>>(), &rows)),
        OutputFormat::Table if result.columns.is_empty() => {
            Ok(format!("Query executed. {row_count} row(s) affected.\n{}", format_query_messages(&result.messages)))
        }
        OutputFormat::Table => Ok(format!(
            "{}\n\n{row_count} row(s)\n{}",
            markdown_table(
                &result.columns.iter().map(String::as_str).collect::<Vec<_>>(),
                &rows,
                &result.columns.iter().map(String::as_str).collect::<Vec<_>>()
            ),
            format_query_messages(&result.messages)
        )),
    }
}

fn format_query_messages(messages: &[QueryMessage]) -> String {
    let mut output = String::new();
    for message in messages {
        output.push_str(&message.format_line());
        output.push('\n');
    }
    output
}

/// Render the per-statement results of a multi-statement script.
///
/// A single-statement script keeps its historical flat shape, so scripts that are
/// merely terminated with `;` do not change their output. Only genuine
/// multi-statement input switches to the per-statement envelope.
fn format_multi_statement(
    connection: &str,
    results: &[BatchStatementResult],
    statement_count: usize,
    use_transaction: bool,
    format: OutputFormat,
) -> Result<String, CliError> {
    let statements: Vec<Value> = results
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let result = &entry.result;
            let rows: Vec<Value> = result
                .rows
                .iter()
                .map(|values| {
                    Value::Object(
                        result.columns.iter().cloned().zip(values.iter().cloned()).collect::<Map<String, Value>>(),
                    )
                })
                .collect();
            let row_count = if result.columns.is_empty() { result.affected_rows } else { result.rows.len() as u64 };
            let mut statement = json!({
                "statement_index": entry.statement_index.unwrap_or(index),
                "columns": result.columns,
                "rows": rows,
                "row_count": row_count,
            });
            if !result.messages.is_empty() {
                statement["messages"] = json!(result.messages);
            }
            statement
        })
        .collect();

    if format == OutputFormat::Json {
        return json_string(&json!({
            "connection": connection,
            "statement_count": statement_count,
            "use_transaction": use_transaction,
            "statements": statements,
        }));
    }
    if format == OutputFormat::Csv {
        // CSV cannot represent several result sets; emit the last result that has
        // columns (matching conventional script runners) or an empty table.
        let Some(last) = results.iter().rev().find(|entry| !entry.result.columns.is_empty()) else {
            return Ok(String::new());
        };
        let rows: Vec<Value> = last
            .result
            .rows
            .iter()
            .map(|values| {
                Value::Object(
                    last.result.columns.iter().cloned().zip(values.iter().cloned()).collect::<Map<String, Value>>(),
                )
            })
            .collect();
        return Ok(csv_table(&last.result.columns.iter().map(String::as_str).collect::<Vec<_>>(), &rows));
    }

    let mut output = String::new();
    for (index, entry) in results.iter().enumerate() {
        let result = &entry.result;
        // A transaction-mode batch reports one merged outcome for the whole script,
        // so labelling it with a statement index would suggest the others were
        // skipped. Only auto-commit mode has genuinely per-statement results.
        if use_transaction {
            output.push_str("-- script committed as one transaction\n");
        } else {
            output.push_str(&format!(
                "-- statement {}/{}\n",
                entry.statement_index.unwrap_or(index) + 1,
                statement_count
            ));
        }
        if result.columns.is_empty() {
            output.push_str(&format!("Query executed. {} row(s) affected.\n", result.affected_rows));
        } else {
            let rows: Vec<Value> = result
                .rows
                .iter()
                .map(|values| {
                    Value::Object(
                        result.columns.iter().cloned().zip(values.iter().cloned()).collect::<Map<String, Value>>(),
                    )
                })
                .collect();
            output.push_str(&markdown_table(
                &result.columns.iter().map(String::as_str).collect::<Vec<_>>(),
                &rows,
                &result.columns.iter().map(String::as_str).collect::<Vec<_>>(),
            ));
            output.push('\n');
        }
        output.push_str(&format_query_messages(&result.messages));
        output.push('\n');
    }
    Ok(output)
}

fn format_capabilities(format: OutputFormat) -> Result<String, CliError> {
    match format {
        OutputFormat::Json => json_string(&json!({
            "directQueryTypes": DIRECT_QUERY_TYPES,
            "bridgeRequiredTypes": BRIDGE_REQUIRED_TYPES,
            "plugins": {
                "list": "dbx plugins list [--json]",
                "tools": "dbx plugins tools <plugin-id> [--json]",
                "call": "dbx plugins call <plugin-id> <tool> [JSON | --file <path|->] [--connection <id-or-name>] [--json]",
                "requiresMcp": false,
                "readOnlyByDefault": true,
                "permissionFlags": ["--allow-writes", "--allow-dangerous"],
                "outputFormats": ["table", "json"]
            },
            "tools": {
                "list": "dbx tools list [--filter name] [--json]",
                "call": "dbx tools call <tool> [JSON | --file <path|->] [--json]",
                "sources": ["builtin-mcp", "plugin-mcp"],
                "pluginToolsMode": "both",
                "readOnlyByDefault": true,
                "permissionFlags": ["--allow-writes", "--allow-dangerous"],
                "savedMcpPolicyEnforced": true,
                "outputFormats": ["table", "json"]
            }
        })),
        OutputFormat::Csv => {
            let rows: Vec<Value> = DIRECT_QUERY_TYPES
                .iter()
                .map(|kind| json!({ "mode": "direct", "type": kind }))
                .chain(BRIDGE_REQUIRED_TYPES.iter().map(|kind| json!({ "mode": "bridge", "type": kind })))
                .chain([json!({ "mode": "plugins", "type": "Installed plugin inventory and native CLI tools (dbx plugins list)" })])
                .chain([json!({ "mode": "tools", "type": "Built-in MCP and installed plugin tools (dbx tools list)" })])
                .collect();
            Ok(csv_table(&["mode", "type"], &rows))
        }
        OutputFormat::Table => {
            let rows = vec![
                json!({ "mode": "Direct", "types": DIRECT_QUERY_TYPES.join(", ") }),
                json!({ "mode": "Requires DBX Desktop", "types": BRIDGE_REQUIRED_TYPES.join(", ") }),
            ];
            Ok(format!(
                "{}\n\nPlugins: dbx plugins list shows all installed plugins with status and diagnostics.\nDiscover: dbx plugins tools <plugin-id> [--json]\nCall: dbx plugins call <plugin-id> <tool> [JSON | --file <path|->] [--connection <id-or-name>] [--json]\nPlugin commands use native CLI permissions, default to read-only, and enforce saved connection and production protections.\n\nAdditional MCP tools: dbx tools list [--filter name] [--json]\nCall: dbx tools call <tool> [JSON | --file <path|->] [--json]\nMCP tools default to read-only; --allow-writes and --allow-dangerous remain subject to saved MCP permissions.\n",
                markdown_table(&["Mode", "Types"], &rows, &["mode", "types"])
            ))
        }
    }
}

async fn diagnostics() -> Diagnostics {
    let app_data_dir = dbx_mcp::paths::app_data_dir().unwrap_or_default();
    let db_path = app_data_dir.join(dbx_mcp::paths::STORAGE_DB_FILE_NAME);
    let bridge_port_file = app_data_dir.join("mcp-bridge-port");
    let db_path_exists = db_path.exists();
    let bridge_port_file_exists = bridge_port_file.exists();
    let bridge_url = if bridge_port_file_exists {
        tokio::fs::read_to_string(&bridge_port_file).await.ok().map(|port| format!("http://127.0.0.1:{}", port.trim()))
    } else {
        None
    };
    let loaded = if db_path_exists {
        match LocalBackend::open(&db_path).await {
            Ok(backend) => backend.load_connections().await,
            Err(error) => Err(error),
        }
    } else {
        Err("DBX database does not exist.".to_string())
    };
    let (load_connections_ok, connections, error) = match loaded {
        Ok(connections) => (true, connections, None),
        Err(error) => (false, Vec::new(), Some(error)),
    };
    // Opening the store can fail for reasons that say nothing about the
    // schema: a headless CLI cannot read a keychain-only encryption key, an
    // unfinished data-security upgrade blocks writes, and so on. Probing the
    // table directly keeps "table missing" apart from "connection loading
    // failed"; when the probe itself cannot read the file, keep the previous
    // load-based answer instead of inventing one.
    let (connections_table_exists, connection_row_count) = if db_path_exists {
        match Storage::open_unmigrated(&db_path).await {
            Ok(storage) => match storage.stored_connection_count().await {
                Ok(Some(count)) => (true, count as usize),
                Ok(None) => (false, 0),
                Err(_) => (load_connections_ok, connections.len()),
            },
            Err(_) => (load_connections_ok, connections.len()),
        }
    } else {
        (false, 0)
    };
    Diagnostics {
        app_data_dir: app_data_dir.display().to_string(),
        db_path: db_path.display().to_string(),
        db_path_exists,
        connections_table_exists,
        connection_row_count,
        load_connections_ok,
        loaded_connection_count: connections.len(),
        load_connections_error: error,
        load_connections_hint: None,
        bridge_port_file: bridge_port_file.display().to_string(),
        bridge_port_file_exists,
        bridge_url,
        direct_query_types: DIRECT_QUERY_TYPES.to_vec(),
        bridge_required_types: BRIDGE_REQUIRED_TYPES.to_vec(),
    }
}

fn format_diagnostics(value: &Diagnostics, format: OutputFormat) -> Result<String, CliError> {
    if format == OutputFormat::Json {
        return json_string(value);
    }
    let rows = vec![
        json!({ "check": "App data directory", "value": value.app_data_dir }),
        json!({ "check": "DBX database", "value": if value.db_path_exists { format!("found ({})", value.db_path) } else { format!("missing ({})", value.db_path) } }),
        json!({ "check": "Connections table", "value": if value.connections_table_exists { format!("{} row(s)", value.connection_row_count) } else { "missing".to_string() } }),
        json!({ "check": "Connection loading", "value": if value.load_connections_ok { format!("ok ({} loaded)", value.loaded_connection_count) } else { format!("failed ({})", value.load_connections_error.as_deref().unwrap_or("unknown error")) } }),
        json!({ "check": "Desktop bridge", "value": if value.bridge_port_file_exists { format!("available ({})", value.bridge_url.as_deref().unwrap_or(&value.bridge_port_file)) } else { "not running".to_string() } }),
        json!({ "check": "Direct query types", "value": value.direct_query_types.join(", ") }),
        json!({ "check": "Bridge-required types", "value": value.bridge_required_types.join(", ") }),
    ];
    if format == OutputFormat::Csv {
        return Ok(csv_table(&["check", "value"], &rows));
    }
    Ok(format!("{}\n", markdown_table(&["Check", "Value"], &rows, &["check", "value"])))
}

fn json_string(value: &impl Serialize) -> Result<String, CliError> {
    serde_json::to_string_pretty(value)
        .map(|value| format!("{value}\n"))
        .map_err(|error| CliError::new("ERROR", error.to_string()))
}

fn optional_object<const N: usize>(fields: [(&str, Option<Value>); N]) -> Value {
    let mut object = Map::new();
    for (key, value) in fields {
        if let Some(value) = value {
            object.insert(key.to_string(), value);
        }
    }
    Value::Object(object)
}

fn markdown_table(headers: &[&str], rows: &[Value], keys: &[&str]) -> String {
    let mut output = format!("| {} |\n| {} |", headers.join(" | "), vec!["---"; headers.len()].join(" | "));
    for row in rows {
        output.push_str(&format!(
            "\n| {} |",
            keys.iter().map(|key| format_cell(&row[*key])).collect::<Vec<_>>().join(" | ")
        ));
    }
    output
}

fn csv_table(headers: &[&str], rows: &[Value]) -> String {
    let mut output = format!("{}\n", headers.join(","));
    for row in rows {
        output.push_str(&format!(
            "{}\n",
            headers.iter().map(|key| csv_cell(&format_cell(&row[*key]))).collect::<Vec<_>>().join(",")
        ));
    }
    output
}

fn format_cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.replace('|', "\\|").replace('\n', " "),
        Value::Bool(value) => value.to_string(),
        other => other.to_string(),
    }
}

fn csv_cell(value: &str) -> String {
    if value.contains([',', '"', '\n']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn usage() -> &'static str {
    r#"Usage:
  dbx doctor [--json]
  dbx capabilities [--json]
  dbx plugins list [--json]
  dbx plugins tools <plugin-id> [--json]
  dbx plugins call <plugin-id> <tool> [JSON | --file <path|->] [--connection <id-or-name>] [--allow-writes] [--allow-dangerous] [--json]
  dbx tools list [--filter name] [--json]
  dbx tools call <tool> [JSON | --file <path|->] [--allow-writes] [--allow-dangerous] [--json]
  dbx agent setup [--skills-dir path] [--force] [--json]
  dbx agent status [--skills-dir path] [--json]
  dbx connections list [--json]
  dbx connections get <id-or-name> [--json]
  dbx connections import --file <path|-> [--passphrase-file <path|->] [--initialize] [--yes] [--json]
  dbx connections import-meatshell --file - --plan <owner-only-plan.json> [--yes] [--json]
  dbx connections add --file <path|-> [--json]
  dbx connections update <id-or-name> --file <path|-> [--json]
  dbx connections update-route --plan <owner-only.json> --file - [--yes] [--json]
  dbx connections remove <id-or-name> --yes [--json]
  dbx schema list <connection> [--schema name] [--json]
  dbx schema describe <connection> <table> [--schema name] [--json]
  dbx query <connection> <sql> [--file path] [--limit n] [--timeout 10s] [--allow-writes] [--allow-dangerous-sql] [--single-transaction] [--json]
  dbx context <connection> [--schema name] [--tables a,b] [--max-tables n] [--json]
  dbx dbml <connection> [--out path] [--notes path] [--schema name] [--database name] [--tables a,b]
  dbx docs <connection> [--out path] [--notes path] [--lang code] [--schema name] [--database name] [--tables a,b]
  dbx open <connection> <table> [--schema name] [--database name] [--json]

Plugin CLI examples:
  dbx plugins list --json
  dbx plugins tools org.example.plugin --json
  dbx plugins call org.example.plugin inspect --connection local --file arguments.json --json
  dbx plugins call org.example.plugin inspect '{"detail":true}' --connection local --json

Plugin commands use native CLI automation and require no MCP enablement. The inventory includes unavailable and UI-only plugins with diagnostics.
Use tool names returned by dbx plugins tools; operations is an alias for tools. --connection accepts a saved connection ID or exact name.
Plugin arguments default to {} and must be a JSON object. Writes require --allow-writes; destructive operations also require --allow-dangerous.
Saved connection read-only and production protections always apply to plugin calls.

Additional tools commands discover built-in MCP and installed plugin MCP tools; meta and flat plugin tools are both exposed.
The optional list filter matches tool names case-insensitively (also accepted as a positional argument).
Tool arguments default to {} and must be a JSON object. --json retains schemas, content, and structured results.
MCP tools default to read-only, even when write environment flags are set. --allow-writes and --allow-dangerous can only narrow saved MCP permissions.
--allow-dangerous requires --allow-writes; --allow-dangerous-sql is an alias. Tool errors exit nonzero."#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_notes_file_accepts_an_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("notes.json");
        std::fs::write(&path, "{}").expect("write");
        assert!(require_notes_file(&path).is_ok());
    }

    #[test]
    fn require_notes_file_rejects_a_mistyped_path() {
        // The regression: without this, `--notes ./typo.json` emitted DBML with
        // every note missing and printed nothing, indistinguishable from a
        // database that genuinely has no documentation.
        let dir = tempfile::tempdir().expect("tempdir");
        let error = require_notes_file(&dir.path().join("typo.json")).expect_err("missing file must error");
        assert_eq!(error.code, "NOTES_NOT_FOUND");
        assert!(error.message.contains("typo.json"), "message names the path: {}", error.message);
    }
    use async_trait::async_trait;
    use dbx_core::{
        agent_events::ToolResult,
        agent_tools::AgentSqlPermissions,
        storage::{McpGlobalPolicy, Storage},
    };
    use dbx_mcp::{backend::new_connection_config, mongo::MongoCommand};

    struct MongoBackend {
        connection: ConnectionConfig,
    }

    impl MongoBackend {
        fn new() -> Self {
            Self {
                connection: new_connection_config(
                    "mongo-test".to_string(),
                    "local-mongo".to_string(),
                    DatabaseType::MongoDb,
                    "127.0.0.1".to_string(),
                    27017,
                    String::new(),
                    String::new(),
                    Some("test".to_string()),
                    false,
                    None,
                )
                .unwrap(),
            }
        }
    }

    #[async_trait]
    impl DbxBackend for MongoBackend {
        async fn load_mcp_global_policy(&self) -> Result<McpGlobalPolicy, String> {
            Ok(McpGlobalPolicy::default())
        }

        async fn load_connections(&self) -> Result<Vec<ConnectionConfig>, String> {
            Ok(vec![self.connection.clone()])
        }

        async fn execute_agent_tool(
            &self,
            _connection: &ConnectionConfig,
            _database: &str,
            _tool_name: &str,
            _arguments: Value,
            _permissions: AgentSqlPermissions,
        ) -> ToolResult {
            panic!("Mongo CLI queries must not fall through to agent SQL execution")
        }

        async fn execute_mongo_command(
            &self,
            _connection: &ConnectionConfig,
            _database: &str,
            command: &MongoCommand,
        ) -> Result<QueryResult, String> {
            assert!(matches!(command, MongoCommand::Insert { collection, .. } if collection == "products"));
            Ok(QueryResult {
                deferred_large_value_cells: Vec::new(),
                columns: Vec::new(),
                column_types: Vec::new(),
                column_sortables: Vec::new(),
                spatial_columns: vec![],
                spatial_values: vec![],
                rows: Vec::new(),
                raw_key_cells: Vec::new(),
                affected_rows: 2,
                execution_time_ms: 0,
                server_execute_time_us: None,
                query_timings_ms: None,
                truncated: false,
                session_id: None,
                has_more: false,
                elasticsearch_raw_body: None,
                messages: Vec::new(),
            })
        }

        async fn add_connection_for_mcp(&self, config: ConnectionConfig) -> Result<ConnectionConfig, String> {
            Ok(config)
        }

        async fn duplicate_connection_for_mcp(
            &self,
            _source_id: &str,
            _copy_id: &str,
            _copy_name: &str,
        ) -> Result<ConnectionConfig, String> {
            Err("not exercised".to_string())
        }

        async fn remove_connection_for_mcp(&self, _connection_id: &str) -> Result<bool, String> {
            Ok(true)
        }
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn parses_existing_json_and_query_flags() {
        let flags =
            parse_flags(&args(&["query", "local", "select 1", "--limit", "50", "--timeout", "10s", "--json"])).unwrap();
        assert_eq!(flags.args, args(&["query", "local", "select 1"]));
        assert_eq!(flags.max_rows, Some(50));
        assert_eq!(flags.timeout_ms, Some(10_000));
        assert!(flags.format == OutputFormat::Json);
    }

    #[test]
    fn parses_agent_skill_setup_flags() {
        let flags =
            parse_flags(&args(&["agent", "setup", "--skills-dir", "/tmp/skills", "--force", "--json"])).unwrap();
        assert_eq!(flags.args, args(&["agent", "setup"]));
        assert_eq!(flags.skills_dir.as_deref(), Some(std::path::Path::new("/tmp/skills")));
        assert!(flags.force);
        assert_eq!(flags.format, OutputFormat::Json);
    }

    #[test]
    fn agent_commands_appear_in_usage_text() {
        assert!(usage().contains("dbx agent setup"));
        assert!(usage().contains("dbx agent status"));
    }

    #[test]
    fn rejects_agent_only_flags_for_other_commands() {
        let force = parse_flags(&args(&["query", "local", "select 1", "--force"])).unwrap();
        assert_eq!(validate_agent_only_flags(&force).unwrap_err().code, "INVALID_OPTION");

        let skills_dir = parse_flags(&args(&["doctor", "--skills-dir", "/tmp/skills"])).unwrap();
        assert_eq!(validate_agent_only_flags(&skills_dir).unwrap_err().code, "INVALID_OPTION");
    }

    #[test]
    fn preserves_double_dash_sql() {
        let flags = parse_flags(&args(&["query", "local", "--json", "--", "-- comment\nselect 1"])).unwrap();
        assert_eq!(flags.args, args(&["query", "local", "-- comment\nselect 1"]));
    }

    #[test]
    fn parses_single_transaction_flag_for_query() {
        let flags = parse_flags(&args(&["query", "local", "--file", "script.sql", "--single-transaction"])).unwrap();
        assert!(flags.single_transaction);
        assert!(validate_agent_only_flags(&flags).is_ok());
    }

    #[test]
    fn rejects_single_transaction_outside_query() {
        let flags = parse_flags(&args(&["schema", "list", "local", "--single-transaction"])).unwrap();
        assert_eq!(validate_agent_only_flags(&flags).unwrap_err().code, "INVALID_OPTION");
    }

    #[test]
    fn single_transaction_is_documented_in_usage() {
        assert!(usage().contains("--single-transaction"));
    }

    #[test]
    fn multi_statement_scripts_are_detected_before_execution() {
        // The regression this guards: `dbx query` used to pass the whole string to
        // execute_query, which runs only the first statement, while the risk
        // classifier scored every statement. A script therefore looked successful
        // after executing a fraction of what it contained.
        let script = "insert into t values (1);\ninsert into t values (2);";
        assert_eq!(split_sql_statements_for_database(script, DatabaseType::Sqlite).len(), 2);

        // A single statement with a trailing semicolon must stay on the flat path
        // so existing one-query output does not change shape.
        assert_eq!(split_sql_statements_for_database("select 1;\n", DatabaseType::Sqlite).len(), 1);

        // Semicolons inside a literal are not statement separators.
        assert_eq!(split_sql_statements_for_database("select ';' as semi;\nselect 2", DatabaseType::Sqlite).len(), 2);
    }

    #[test]
    fn rejects_unknown_options_with_stable_code() {
        let error = parse_flags(&args(&["connections", "list", "--wat"])).unwrap_err();
        assert_eq!(error.code, "UNKNOWN_OPTION");
    }

    #[test]
    fn formats_csv_using_existing_escaping_rules() {
        let rows = vec![json!({ "name": "alpha,beta", "value": "a\"b" })];
        assert_eq!(csv_table(&["name", "value"], &rows), "name,value\n\"alpha,beta\",\"a\"\"b\"\n");
    }

    #[test]
    fn dangerous_sql_requires_explicit_permission() {
        let risk = classify_sql_risk_for_database("drop table users", DatabaseType::Postgres).unwrap();
        assert_eq!(risk, SqlRisk::Ddl);
    }

    #[test]
    fn format_query_renders_server_messages_in_table_output() {
        let mut result = QueryResult {
            deferred_large_value_cells: Vec::new(),
            columns: Vec::new(),
            column_types: Vec::new(),
            column_sortables: Vec::new(),
            spatial_columns: vec![],
            spatial_values: vec![],
            rows: Vec::new(),
            raw_key_cells: Vec::new(),
            affected_rows: 1,
            execution_time_ms: 0,
            server_execute_time_us: None,
            query_timings_ms: None,
            truncated: false,
            session_id: None,
            has_more: false,
            elasticsearch_raw_body: None,
            messages: vec![
                QueryMessage {
                    severity: "notice".to_string(),
                    message: "hello world".to_string(),
                    code: Some("00000".to_string()),
                    detail: None,
                    hint: Some("use a table".to_string()),
                },
                QueryMessage {
                    severity: "WARNING".to_string(),
                    message: "careful".to_string(),
                    code: None,
                    detail: None,
                    hint: None,
                },
            ],
        };
        let output = format_query("local", &result, OutputFormat::Table).unwrap();
        assert_eq!(
            output,
            "Query executed. 1 row(s) affected.\nNOTICE: hello world (code: 00000, hint: use a table)\nWARNING: careful\n"
        );

        let output = format_query("local", &result, OutputFormat::Json).unwrap();
        let value: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            value["messages"],
            json!([
                { "severity": "notice", "message": "hello world", "code": "00000", "hint": "use a table" },
                { "severity": "WARNING", "message": "careful" },
            ])
        );

        result.messages = Vec::new();
        let output = format_query("local", &result, OutputFormat::Table).unwrap();
        assert_eq!(output, "Query executed. 1 row(s) affected.\n");

        let output = format_query("local", &result, OutputFormat::Json).unwrap();
        let value: Value = serde_json::from_str(&output).unwrap();
        assert!(value.get("messages").is_none());
    }

    #[tokio::test]
    async fn routes_legacy_mongo_insert_through_shared_mongo_backend() {
        let flags = parse_flags(&args(&[
            "query",
            "local-mongo",
            "db.products.insert([{name: 'first'}, {name: 'second'}])",
            "--allow-writes",
            "--json",
        ]))
        .unwrap();
        let output = run_with_backend(&MongoBackend::new(), flags).await.unwrap();
        let value: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["connection"], "local-mongo");
        assert_eq!(value["row_count"], 2);
        assert_eq!(value["columns"], json!([]));
    }

    #[tokio::test]
    async fn blocks_mongo_writes_without_explicit_permission() {
        let flags =
            parse_flags(&args(&["query", "local-mongo", "db.products.insertOne({name: 'demo'})", "--json"])).unwrap();
        let error = run_with_backend(&MongoBackend::new(), flags).await.unwrap_err();
        assert_eq!(error.code, "SQL_BLOCKED");
    }

    #[tokio::test]
    #[ignore = "requires DBX_MCP_TEST_MONGO_HOST and DBX_MCP_TEST_MONGO_PASSWORD"]
    async fn executes_legacy_mongo_insert_without_desktop_process() {
        let host = env::var("DBX_MCP_TEST_MONGO_HOST").expect("MongoDB host");
        let port = env::var("DBX_MCP_TEST_MONGO_PORT")
            .unwrap_or_else(|_| "27017".to_string())
            .parse::<u16>()
            .expect("MongoDB port");
        let password = env::var("DBX_MCP_TEST_MONGO_PASSWORD").expect("MongoDB password");
        let directory = tempfile::tempdir().expect("temporary data directory");
        let db_path = directory.path().join("dbx.db");
        let storage = Storage::open(&db_path).await.expect("open storage");
        let mut connection = new_connection_config(
            "mongo-cli-e2e".to_string(),
            "mongo-cli-e2e".to_string(),
            DatabaseType::MongoDb,
            host,
            port,
            "root".to_string(),
            password,
            Some("dbx_mcp_test".to_string()),
            false,
            None,
        )
        .unwrap();
        connection.url_params = Some("authSource=admin".to_string());
        storage.save_connections(&[connection]).await.expect("save connection");
        let backend = LocalBackend::open(&db_path).await.expect("open local backend");

        let cleanup = parse_flags(&args(&[
            "query",
            "mongo-cli-e2e",
            "db.items.deleteMany({_id: {$in: ['rust-cli-e2e-1', 'rust-cli-e2e-2']}})",
            "--allow-writes",
        ]))
        .unwrap();
        run_with_backend(&backend, cleanup).await.expect("initial cleanup");

        let insert = parse_flags(&args(&[
            "query",
            "mongo-cli-e2e",
            "db.items.insert([{_id: 'rust-cli-e2e-1', name: 'Ada'}, {_id: 'rust-cli-e2e-2', name: 'Grace'}])",
            "--allow-writes",
            "--json",
        ]))
        .unwrap();
        let inserted: Value = serde_json::from_str(&run_with_backend(&backend, insert).await.unwrap()).unwrap();
        assert_eq!(inserted["row_count"], 2);

        let find = parse_flags(&args(&[
            "query",
            "mongo-cli-e2e",
            "db.items.find({_id: {$in: ['rust-cli-e2e-1', 'rust-cli-e2e-2']}}).sort({_id: 1})",
            "--json",
        ]))
        .unwrap();
        let found: Value = serde_json::from_str(&run_with_backend(&backend, find).await.unwrap()).unwrap();
        assert_eq!(found["row_count"], 2);
        assert_eq!(found["rows"][0]["name"], "Ada");
        assert_eq!(found["rows"][1]["name"], "Grace");

        let cleanup = parse_flags(&args(&[
            "query",
            "mongo-cli-e2e",
            "db.items.deleteMany({_id: {$in: ['rust-cli-e2e-1', 'rust-cli-e2e-2']}})",
            "--allow-writes",
        ]))
        .unwrap();
        run_with_backend(&backend, cleanup).await.expect("final cleanup");
    }

    #[test]
    fn parses_the_out_flag() {
        let flags = parse_flags(&args(&["dbml", "local", "--out", "schema.dbml"])).expect("parse");
        assert_eq!(flags.args, args(&["dbml", "local"]));
        assert_eq!(flags.out.as_deref(), Some(std::path::Path::new("schema.dbml")));
    }

    #[test]
    fn out_requires_a_value() {
        let error = parse_flags(&args(&["dbml", "local", "--out"])).expect_err("should fail");
        assert_eq!(error.code, "INVALID_OPTION");
    }

    #[test]
    fn parses_the_notes_flag() {
        let flags = parse_flags(&args(&["dbml", "local", "--notes", "docs/dbx-docs.json"])).expect("parse");
        assert_eq!(flags.args, args(&["dbml", "local"]));
        assert_eq!(flags.notes.as_deref(), Some(std::path::Path::new("docs/dbx-docs.json")));
    }

    #[test]
    fn notes_requires_a_value() {
        let error = parse_flags(&args(&["dbml", "local", "--notes"])).expect_err("should fail");
        assert_eq!(error.code, "INVALID_OPTION");
    }

    #[test]
    fn notes_appears_in_the_usage_text() {
        assert!(usage().contains("--notes"), "got: {}", usage());
    }

    #[test]
    fn dbml_appears_in_the_usage_text() {
        assert!(usage().contains("dbx dbml <connection>"), "got: {}", usage());
    }

    #[test]
    fn parses_the_lang_flag() {
        let flags = parse_flags(&args(&["docs", "local", "--lang", "zh-CN"])).expect("parse");
        assert_eq!(flags.args, args(&["docs", "local"]));
        assert_eq!(flags.lang.as_deref(), Some("zh-CN"));
    }

    #[test]
    fn lang_requires_a_value() {
        parse_flags(&args(&["docs", "local", "--lang"])).expect_err("should fail");
    }

    #[test]
    fn docs_appears_in_the_usage_text() {
        assert!(usage().contains("dbx docs <connection>"), "got: {}", usage());
    }
    #[derive(Default)]
    struct BatchBackend {
        results: Vec<BatchStatementResult>,
        expected_transaction: Option<bool>,
        error: Option<String>,
    }

    #[async_trait]
    impl DbxBackend for BatchBackend {
        async fn load_mcp_global_policy(&self) -> Result<McpGlobalPolicy, String> {
            panic!("batch formatting tests must not load user policy")
        }

        async fn load_connections(&self) -> Result<Vec<ConnectionConfig>, String> {
            panic!("batch formatting tests must not load user connections")
        }

        async fn execute_agent_tool(
            &self,
            _connection: &ConnectionConfig,
            _database: &str,
            _tool_name: &str,
            _arguments: Value,
            _permissions: AgentSqlPermissions,
        ) -> ToolResult {
            panic!("batch queries must not fall through to agent execution")
        }

        async fn execute_batch(
            &self,
            _connection: &ConnectionConfig,
            database: &str,
            schema: Option<&str>,
            sql: &str,
            options: QueryExecutionOptions,
        ) -> Result<Vec<BatchStatementResult>, String> {
            assert_eq!(database, "test");
            assert_eq!(schema, None);
            assert_eq!(sql, "CALL multi_results(); SELECT 2");
            assert_eq!(options.max_rows, Some(5));
            assert_eq!(options.timeout_secs, Some(7));
            assert_eq!(options.use_transaction, self.expected_transaction);
            match &self.error {
                Some(error) => Err(error.clone()),
                None => Ok(self.results.clone()),
            }
        }

        async fn add_connection_for_mcp(&self, _config: ConnectionConfig) -> Result<ConnectionConfig, String> {
            panic!("batch tests must not modify connections")
        }

        async fn duplicate_connection_for_mcp(
            &self,
            _source_id: &str,
            _copy_id: &str,
            _copy_name: &str,
        ) -> Result<ConnectionConfig, String> {
            panic!("batch tests must not modify connections")
        }

        async fn remove_connection_for_mcp(&self, _connection_id: &str) -> Result<bool, String> {
            panic!("batch tests must not modify connections")
        }
    }

    fn indexed_batch_result(statement_index: Option<usize>, value: i32) -> BatchStatementResult {
        BatchStatementResult {
            result: QueryResult {
                deferred_large_value_cells: Vec::new(),
                columns: vec!["value".to_string()],
                column_types: Vec::new(),
                column_sortables: Vec::new(),
                spatial_columns: Vec::new(),
                spatial_values: Vec::new(),
                rows: vec![vec![json!(value)]],
                raw_key_cells: Vec::new(),
                affected_rows: 0,
                execution_time_ms: 0,
                server_execute_time_us: None,
                query_timings_ms: None,
                truncated: false,
                session_id: None,
                has_more: false,
                elasticsearch_raw_body: None,
                messages: Vec::new(),
            },
            execution_error: false,
            statement_index,
            error_message: None,
            merged: false,
            transaction_state: None,
            transaction_outcome: None,
        }
    }

    #[tokio::test]
    async fn transaction_batch_forwards_true_and_formats_merged_result() {
        let mut merged = indexed_batch_result(None, 42);
        merged.merged = true;
        let backend = BatchBackend { results: vec![merged], expected_transaction: Some(true), ..Default::default() };
        let mut connection = MongoBackend::new().connection;
        connection.db_type = DatabaseType::Mysql;
        let output = run_multi_statement(
            &backend,
            &connection,
            "test",
            "CALL multi_results(); SELECT 2",
            2,
            Some(5),
            Some(7),
            true,
            "local",
            OutputFormat::Json,
        )
        .await
        .unwrap();
        let output: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(output["use_transaction"], true);
        assert_eq!(output["statement_count"], 2);
        assert_eq!(output["statements"].as_array().unwrap().len(), 1);
        assert_eq!(output["statements"][0]["rows"][0]["value"], 42);
    }

    #[tokio::test]
    async fn transaction_batch_maps_merged_backend_error_without_losing_detail() {
        let backend = BatchBackend {
            expected_transaction: Some(true),
            error: Some("transaction rolled back: second statement failed".to_string()),
            ..Default::default()
        };
        let mut connection = MongoBackend::new().connection;
        connection.db_type = DatabaseType::Mysql;
        let error = run_multi_statement(
            &backend,
            &connection,
            "test",
            "CALL multi_results(); SELECT 2",
            2,
            Some(5),
            Some(7),
            true,
            "local",
            OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "BATCH_FAILED");
        assert_eq!(error.message, "transaction rolled back: second statement failed");
    }

    #[tokio::test]
    async fn nontransaction_batch_preserves_backend_error_code() {
        let backend = BatchBackend { error: Some("backend unavailable".to_string()), ..Default::default() };
        let mut connection = MongoBackend::new().connection;
        connection.db_type = DatabaseType::Mysql;
        let error = run_multi_statement(
            &backend,
            &connection,
            "test",
            "CALL multi_results(); SELECT 2",
            2,
            Some(5),
            Some(7),
            false,
            "local",
            OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "ERROR");
        assert_eq!(error.message, "backend unavailable");
    }

    #[tokio::test]
    async fn batch_failure_uses_source_statement_after_multiple_results() {
        let mut failure = indexed_batch_result(Some(1), 0);
        failure.execution_error = true;
        failure.error_message = Some("  unknown table  ".to_string());
        let backend = BatchBackend {
            results: vec![indexed_batch_result(Some(0), 11), indexed_batch_result(Some(0), 12), failure],
            ..Default::default()
        };
        let mut connection = MongoBackend::new().connection;
        connection.db_type = DatabaseType::Mysql;
        let error = run_multi_statement(
            &backend,
            &connection,
            "test",
            "CALL multi_results(); SELECT 2",
            2,
            Some(5),
            Some(7),
            false,
            "local",
            OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "BATCH_FAILED");
        assert_eq!(error.message, "Statement 2 of 2 failed: unknown table");
    }

    #[tokio::test]
    async fn batch_failure_without_source_metadata_preserves_position_fallback() {
        let mut failure = indexed_batch_result(None, 0);
        failure.execution_error = true;
        failure.error_message = None;
        let backend = BatchBackend { results: vec![indexed_batch_result(None, 11), failure], ..Default::default() };
        let mut connection = MongoBackend::new().connection;
        connection.db_type = DatabaseType::Mysql;
        let error = run_multi_statement(
            &backend,
            &connection,
            "test",
            "CALL multi_results(); SELECT 2",
            2,
            Some(5),
            Some(7),
            false,
            "local",
            OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "BATCH_FAILED");
        assert_eq!(error.message, "Statement 2 of 2 failed: statement failed");
    }

    #[tokio::test]
    async fn batch_success_keeps_result_order_and_source_statement_count() {
        let backend = BatchBackend {
            results: vec![
                indexed_batch_result(Some(0), 11),
                indexed_batch_result(Some(0), 12),
                indexed_batch_result(Some(1), 22),
            ],
            ..Default::default()
        };
        let mut connection = MongoBackend::new().connection;
        connection.db_type = DatabaseType::Mysql;
        let output = run_multi_statement(
            &backend,
            &connection,
            "test",
            "CALL multi_results(); SELECT 2",
            2,
            Some(5),
            Some(7),
            false,
            "local",
            OutputFormat::Json,
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["statement_count"], 2);
        assert_eq!(parsed["statements"].as_array().unwrap().len(), 3);
        for (result_index, (statement_index, value)) in [(0, 11), (0, 12), (1, 22)].into_iter().enumerate() {
            assert_eq!(parsed["statements"][result_index]["statement_index"], statement_index);
            assert_eq!(parsed["statements"][result_index]["rows"][0]["value"], value);
        }
        let table = format_multi_statement("local", &backend.results, 2, false, OutputFormat::Table).unwrap();
        assert_eq!(table.matches("-- statement 1/2").count(), 2);
        assert_eq!(table.matches("-- statement 2/2").count(), 1);
        assert!(!table.contains("-- statement 3/"));
    }

    #[test]
    fn batch_formatter_without_source_metadata_preserves_position_fallback() {
        let results = vec![indexed_batch_result(None, 11), indexed_batch_result(None, 22)];
        let output = format_multi_statement("local", &results, 2, false, OutputFormat::Json).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["statement_count"], 2);
        assert_eq!(parsed["statements"][0]["statement_index"], 0);
        assert_eq!(parsed["statements"][1]["statement_index"], 1);
    }

    #[test]
    fn empty_batch_output_preserves_source_count_without_inventing_results() {
        let output = format_multi_statement("local", &[], 2, false, OutputFormat::Json).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["statement_count"], 2);
        assert_eq!(parsed["statements"], json!([]));
        assert_eq!(format_multi_statement("local", &[], 2, false, OutputFormat::Csv).unwrap(), "");
        assert_eq!(format_multi_statement("local", &[], 2, false, OutputFormat::Table).unwrap(), "");
    }

    #[test]
    fn batch_csv_uses_last_column_result_without_reordering_or_selecting_trailing_dml() {
        let first = indexed_batch_result(Some(0), 11);
        let last_columns = indexed_batch_result(Some(0), 22);
        let mut dml = indexed_batch_result(Some(1), 0);
        dml.result.columns.clear();
        dml.result.rows.clear();
        dml.result.affected_rows = 3;
        let expected = format_query("local", &last_columns.result, OutputFormat::Csv).unwrap();
        let results = vec![first, last_columns, dml.clone()];
        assert_eq!(format_multi_statement("local", &results, 2, false, OutputFormat::Csv).unwrap(), expected);
        assert_eq!(format_multi_statement("local", &[dml], 1, false, OutputFormat::Csv).unwrap(), "");
    }
    #[test]
    fn merged_transaction_output_counts_sql_not_merged_result_entries() {
        let mut merged = indexed_batch_result(None, 22);
        merged.merged = true;
        let results = vec![merged];
        let output = format_multi_statement("local", &results, 2, true, OutputFormat::Json).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["statement_count"], 2);
        assert_eq!(parsed["use_transaction"], true);
        assert_eq!(parsed["statements"].as_array().unwrap().len(), 1);
        let table = format_multi_statement("local", &results, 2, true, OutputFormat::Table).unwrap();
        assert_eq!(table.matches("-- script committed as one transaction").count(), 1);
        assert!(!table.contains("-- statement"));
    }
}
