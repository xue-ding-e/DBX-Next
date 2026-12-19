# DBX Plugin Tools

DBX-Next exposes installed plugins to the CLI and to agents. Plugin access does **not**
require DBX MCP: discovery and calls use the backend's CLI API, so no MCP client,
MCP allowlist, or MCP execution mode is a prerequisite.

Two surfaces exist and they are not the same:

| Surface | Command | Policy | Tool names |
| --- | --- | --- | --- |
| Plugin CLI | `dbx plugins …` | Native CLI only; no saved MCP policy | Plugin-local names (`nats_overview`) |
| Unified tools | `dbx tools …` | Enforces the saved MCP policy | MCP-exposed names (`dbx_<prefix>__<tool>`) |

Prefer `dbx plugins …` when the user names a plugin or a plugin-backed connection.
Use `dbx tools …` when the user expects the same tool surface an MCP client would see.

## Version gate

Run `dbx capabilities --json` first. A CLI that reports a `plugins` object supports
these commands and lists the permission flags it accepts. A CLI whose `--help` has no
`dbx plugins` line predates plugin support: report that the installed CLI is older than
the repository build, and do not claim plugin access. Do not invent a plugin command
that the installed binary rejects as unknown usage.

## Discover installed plugins

```bash
dbx plugins list --json
dbx plugins list
```

The inventory reports one row per installed plugin:

| Field | Meaning |
| --- | --- |
| `id` | Plugin ID used by every other command (for example `com.astergaze.nats`) |
| `name` | Display name |
| `version` | Installed plugin version |
| `status` | `ready`, `uninspected`, `unavailable`, `incompatible`, or `ui-only` |
| `toolCount` | Number of callable CLI tools |
| `connectionCount` | Saved connections that belong to this plugin |
| `diagnostic` | Why the plugin has no callable tools, when it has none |

Status handling:

- `ready`: callable tools exist; continue with `dbx plugins tools <plugin-id>`.
- `uninspected`: native operations have not been probed yet; run `dbx plugins tools <plugin-id>` once to inspect the backend.
- `unavailable` / `incompatible`: report the `diagnostic`; do not retry blindly.
- `ui-only`: the plugin ships a GUI only and exposes no backend operations. Do not try to reach it through the CLI.

## Inspect a plugin's tools

```bash
dbx plugins tools com.astergaze.nats --json
```

The response contains `pluginId`, `pluginName`, and `tools[]` with `name`, `description`,
`inputSchema`, `annotations`, and `readOnly`. Read `inputSchema` before building
arguments; never guess field names. A tool with `readOnly: false` is not a read
operation even when its name looks harmless.

## Call a plugin tool

```bash
dbx plugins call <plugin-id> <tool> [JSON | --file <path|->] [--connection <id-or-name>] [--json]
```

- Arguments are one JSON object. Pass it inline, through `--file <path>`, or through
  `--file -` for non-terminal stdin. Prefer `--file` for long or non-ASCII payloads and
  for any shell where inline JSON quoting is fragile (notably PowerShell).
- `--connection` binds one saved connection whose type is that plugin. The host injects
  the connection fields; never put host, port, user, password, or token in the arguments.
- The CLI is read-only by default. `--allow-writes` enables ordinary mutations;
  destructive operations additionally require `--allow-dangerous`.
- `--json` returns the plugin payload unchanged. Table output is for people.

```bash
dbx plugins call com.astergaze.nats nats_overview --connection '生产 NATS (csxs 4C)' --json
dbx plugins call com.astergaze.nats nats_streams_list --connection '生产 NATS (csxs 4C)' --json
dbx plugins call com.astergaze.nats nats_consumers_list '{"stream":"ORDERS"}' --connection '生产 NATS (csxs 4C)' --json
dbx plugins call com.astergaze.nats nats_kv_get '{"bucket":"config","key":"feature.flags"}' --connection '生产 NATS (csxs 4C)' --json
```

## Unified tool surface

```bash
dbx tools list [--filter <name>] [--json]
dbx tools call <tool> [JSON | --file <path|->] [--json]
```

`dbx tools list` merges built-in MCP tools and installed plugin tools (`sources`:
`builtin-mcp`, `plugin-mcp`). Unlike `dbx plugins call`, this path enforces the saved MCP
policy, so a tool can be blocked by policy that would run through `dbx plugins call`.
Never weaken the policy to make a call succeed; explain the block instead.

## NATS plugin reference

`com.astergaze.nats` (JetStream, KV, Object Store, core NATS) is the reference plugin in
this repository. Tool names are stable within a plugin version; confirm with
`dbx plugins tools` before using them in a report.

| Access | Tools |
| --- | --- |
| Read | `nats_overview`, `nats_services_list`, `nats_streams_list`, `nats_stream_get`, `nats_stream_messages`, `nats_consumers_list`, `nats_kv_buckets_list`, `nats_kv_keys_list`, `nats_kv_get`, `nats_kv_history`, `nats_object_stores_list`, `nats_objects_list`, `nats_object_get` |
| Write | `nats_stream_save`, `nats_kv_bucket_create`, `nats_object_store_create` |
| Full (destructive or side-effecting) | `nats_stream_purge`, `nats_stream_delete`, `nats_message_delete`, `nats_consumer_delete`, `nats_kv_bucket_delete`, `nats_kv_put`, `nats_kv_delete`, `nats_object_put`, `nats_object_delete`, `nats_publish`, `nats_request`, `nats_subscribe`, `nats_feed_stop` |

Notes that change how you report results:

- `nats_publish` and `nats_request` are not read-only: subscribers and responders may
  perform arbitrary writes. Treat them as writes even when the payload is trivial.
- `nats_subscribe` with a `queue` joins a queue group and can divert messages from
  other consumers. Treat it as a write and do not use it on a shared production subject
  without explicit approval.
- `nats_subscribe` and `nats_kv_watch` are bounded snapshots, not persistent sessions:
  they collect events for at most 30 seconds and 200 messages, then unsubscribe or stop
  the watch before returning. Events are capped near 100/second and bodies above 64 KiB
  are truncated with encoding/size metadata. Do not describe them as live monitoring.
- `nats_stream_messages` pages backward with an exclusive `before` cursor and does not
  acknowledge or consume messages. Deleted sequences can shorten a page.
- `nats_kv_keys_list` returns at most 1,000 keys and cannot continue; `truncated: true`
  means more keys exist.

## Failure handling

| Code | Meaning and action |
| --- | --- |
| `PLUGIN_NOT_FOUND` | `dbx plugins tools` could not resolve the plugin ID. Re-run `dbx plugins list --json` and use an exact `id`. |
| `PLUGIN_TOOLS_UNAVAILABLE` | The plugin exists but has no callable CLI tools. Report the `status` and `diagnostic`; suggest the Desktop UI or an updated plugin. |
| `PLUGIN_ERROR` | The call itself was rejected. The message usually carries the specific cause, for example `PLUGIN_TOOL_NOT_FOUND` when the tool name does not exist for that plugin. Re-read `dbx plugins tools <plugin-id>` and fix the tool name, `--connection`, or arguments. |
| Unknown-usage rejection for `dbx plugins` | The installed CLI predates plugin support. Report the version gap; do not improvise another client. |

Do not fall back to a raw NATS client, a Python driver, or direct SQLite access to work
around a plugin rejection.