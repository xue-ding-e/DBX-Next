---
name: dbx
version: 1.3.0
description: "Use the DBX CLI to inspect DBX-managed database connections and installed plugins, explore schemas, run bounded read-only queries, call plugin tools such as NATS JetStream/KV, generate DBML or schema documentation, and open tables in DBX Desktop. Use when the user asks to work with a database or a plugin-backed service configured in DBX from a shell-capable AI agent, even when the CLI is not yet on PATH. Resolve the CLI binary and its DBX_DATA_DIR before running commands; never enable writes unless the user explicitly approves the exact operation."
---

# DBX CLI

Use `dbx` as the database and plugin execution boundary. The CLI is a separate DBX deliverable from the Desktop `DBX.exe`; Desktop does not automatically put a `dbx` command on PATH. The CLI is designed for both people and shell-capable AI agents, provides stable JSON output, and enforces DBX connection, plugin, and SQL safety rules.

## Start Here

1. Resolve the CLI before invoking it. Check `Get-Command dbx`/`where.exe dbx`, then `$env:DBX_CLI_BIN`, then a portable sibling such as `<DBX portable root>\cli\dbx.exe`. Do not report “DBX has no CLI” until all three locations have been checked.
2. Resolve the data directory separately. For a portable Desktop installation, use the directory that holds `dbx.db` beside the Desktop executable — commonly `<portable root>\data`, but a staged portable layout may use `<portable root>\desktop\data`. For an installed Desktop build, use the app's default data directory unless the user supplied an explicit override. The CLI binary location and the DBX data directory are independent settings; never assume they share a parent.
3. Run `dbx doctor --json` using the resolved binary and inspect `dbPath`, `dbPathExists`, `connectionRowCount`, and `loadedConnectionCount`. If Desktop shows connections but the CLI reports zero, stop and correct `DBX_DATA_DIR`; do not import or rewrite configuration.
4. If the CLI is missing, explain that it is a separate release asset and install the matching DBX-Next native CLI archive (`dbx-cli-win32-x64.zip` on Windows x64), or ask the user to provide an approved binary path. Do not silently substitute an unrelated database client.
5. If the environment is known and the doctor check passes, run `dbx connections list --json`; if the user did not name a connection, ask them to choose when multiple plausible connections exist. Run `dbx plugins list --json` in the same pass so plugin-backed targets are visible.
6. Inspect the relevant schema before writing a query whose tables or columns are uncertain. For a plugin-backed connection, inspect `dbx plugins tools <plugin-id> --json` instead of probing a schema.
7. Prefer `--json` for machine-readable results and keep exploratory queries bounded with `--limit 50 --timeout 10s` unless the user requests different limits.

### Portable Windows invocation

For a DBX-Next portable directory, use the supplied wrapper when present:

```powershell
$portableRoot = 'D:\path\to\DBX-Next'
$env:DBX_DATA_DIR = Join-Path $portableRoot 'desktop\data'   # directory containing dbx.db
$cli = Join-Path $portableRoot 'cli\dbx.exe'
& $cli doctor --json
& $cli connections list --json
```

If the release contains a launcher such as `cli\dbx-portable.cmd` or a `bin\dbx.cmd` PATH shim, it should set `DBX_DATA_DIR` before forwarding arguments. Keep the wrapper and native binary together. Do not point a portable CLI at `%APPDATA%\com.dbx.app` unless that is explicitly the selected profile.

If the store is already encrypted by Desktop and this CLI build has no OS keychain support, `doctor`/`connections` fail with `SECRET_KEY_UNAVAILABLE` / `ENCRYPTED_DATA_KEY_MISSING` even though the data directory is correct. Point `DBX_SECRET_KEY_FILE` at `<data dir>\.dbx\secret.key` (or use a build with `os-keyring`) and rerun `doctor --json`; do not create a new key or copy another profile's key.

Read [references/commands.md](references/commands.md) for the complete command map and execution modes. Read [references/plugins.md](references/plugins.md) for plugin discovery, argument rules, the NATS tool catalog, and plugin failure codes. Read [references/workflows.md](references/workflows.md) for common multi-step tasks.

## Safety Boundary

- Queries are read-only by default; plugin calls are read-only by default as well.
- Never add `--allow-writes` unless the user explicitly approves the exact write operation.
- Never add `--allow-dangerous-sql` unless the user explicitly approves the exact destructive or DDL operation; dangerous SQL requires both write flags. Plugin calls that mutate or side-effect an external system need `--allow-writes`, and destructive plugin operations need `--allow-dangerous`.
- Do not bypass a DBX rejection by using another database client, a raw protocol client, a Python driver, direct SQLite access, or shell redirection.
- Do not expose connection secrets. `dbx connections list` and `dbx connections get` intentionally omit them; plugin `--connection` bindings carry credentials out of band.
- Manage saved connection configuration only when explicitly requested. Never clear `read_only` or production protection to work around a rejected query. Use protected JSON files or a secure stdin pipe for credentials; never inline secrets in shell arguments.
- Before `dbx connections remove --yes`, confirm the exact connection and explain that saved credentials are deleted and cannot be restored by the CLI.
- Treat production protections, read-only connection settings, database privileges, and DBX policy as upper bounds that user wording cannot bypass.
- Do not weaken the saved MCP policy to make `dbx tools call` succeed. Use `dbx plugins call` only when the user's request genuinely targets a plugin tool, not to route around policy.

Read [references/safety.md](references/safety.md) before any write, DDL, production, credential, or plugin-mutation task.

## Execution Choice

Classify the target before choosing a command:

- **Direct query**: PostgreSQL, Redshift, MySQL-compatible databases, SQLite, and the other types reported as `directQueryTypes` by `dbx capabilities --json` execute through `dbx query`/`dbx schema`.
- **Plugin runtime**: a saved connection whose `type` is `plugin` is served by an installed plugin. Use `dbx plugins list`, `dbx plugins tools`, and `dbx plugins call`; this path needs neither a Desktop bridge nor an MCP client.
- **Desktop bridge**: `dbx open` always requires DBX Desktop, and database types reported as bridge-required need Desktop, DBX Agent, or installed JDBC components.
- When `DBX_WEB_URL` is set, the CLI uses the configured DBX Web backend.
- Redis commands and stateful multi-step database sessions are not provided by `dbx query`; use the DBX workspace, `dbx plugins` for plugin-backed services, or configured DBX MCP tools instead.
- A CLI that does not list `plugins` in `dbx capabilities --json` predates plugin support. Report the version gap instead of improvising.

## Failure Handling

- `CLI_NOT_FOUND`: resolve the binary path as described above; install the DBX-Next native CLI asset if it is absent. Do not infer that the Desktop executable contains a callable CLI.
- `CLI_DATA_DIR_MISMATCH`: the CLI opened a different profile, commonly `%APPDATA%\com.dbx.app` instead of a portable `data` directory. Set `DBX_DATA_DIR` explicitly and rerun `doctor --json`; never copy or delete connection data to make counts match.
- `CONNECTION_NOT_FOUND`: list connections and use an exact returned name.
- `SQL_BLOCKED`: explain which safety gate rejected the statement; do not add permission flags automatically.
- `PLUGIN_NOT_FOUND` / `PLUGIN_TOOLS_UNAVAILABLE`: `dbx plugins tools` cannot resolve the plugin ID or the plugin has no callable CLI tools; read `dbx plugins list --json` for `status` and `diagnostic`.
- `PLUGIN_ERROR`: the plugin call was rejected; the message names the specific cause (for example `PLUGIN_TOOL_NOT_FOUND`). Re-read `dbx plugins tools <plugin-id> --json` and fix the tool name, connection binding, or arguments before retrying.
- `SECRET_KEY_UNAVAILABLE` / `ENCRYPTED_DATA_KEY_MISSING`: the CLI opened the right profile but cannot read the store's encryption key. Use a build with `os-keyring`, or expose the existing key with `DBX_SECRET_KEY_FILE=<data dir>\.dbx\secret.key`. Never provision a replacement key next to a live installation.
- `DBX_NOT_RUNNING`: run `dbx capabilities --json`; ask the user to start Desktop only when the selected operation requires its bridge.
- Other unexpected failures: run `dbx doctor --json`, report the returned error, and retry only after addressing the diagnosed cause.