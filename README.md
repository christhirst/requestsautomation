# OIM Provisioning Task Automation (`requestsautomation`)

A Rust gRPC service for querying, filtering, sorting, persisting, and remediating failed provisioning tasks in **Oracle Identity Manager / Oracle Identity Governance (OIM 12.2.1.4)** via the [Self Service ProvisioningTask REST API](https://docs.oracle.com/en/middleware/idm/identity-governance/12.2.1.4/oimss/api-provisioningtask.html) (specifically [`GET /provtasks`](https://docs.oracle.com/en/middleware/idm/identity-governance/12.2.1.4/oimss/op-provtasks-get.html) and `PUT /provtasks/{taskid}`).

---

## Key Features

1. **Combined OIM REST Query Filtering (`urlfilter`)**:
   - Avoids repetitive filter definitions by expanding multi-key attribute filter lists into their Cartesian `AND` combinations (note: spaces inside OIM attribute names are encoded as `::` in `q=`).
   - For example, configuring:
     ```toml
     urlfilter = [
       ["Objects.Name", ["AD User", "OID User"]],
       ["Process::Instance.Task::Details.Status", ["Rejected", "Pending"]]
     ]
     ```
     automatically expands into:
     - `Objects.Name+eq+AD User AND Process::Instance.Task::Details.Status+eq+Rejected`
     - `Objects.Name+eq+AD User AND Process::Instance.Task::Details.Status+eq+Pending`
     - `Objects.Name+eq+OID User AND Process::Instance.Task::Details.Status+eq+Rejected`
     - `Objects.Name+eq+OID User AND Process::Instance.Task::Details.Status+eq+Pending`
   - Each expanded filter is requested via `GET <baseurl><urlput>?q=<filter>` (or appended with `AND` when `urlget` already contains `?q=...`).
2. **In-Memory Data Processing & Sorting with Polars**:
   - Converts OIM `ProvisioningTask` JSON fields (`Process Instance.Task Information.Creation Date`, `Objects.Name`, `Process Instance.Task Details.Key`, `Process Definition.Tasks.Task Name`, `Process Instance.Task Information.Target User`) into a Polars `DataFrame`.
   - Filters tasks by Application/Object Name (`filter1` / `filter_object`) and Task Name (`filter2` / `filter_task`).
   - Parses task creation timestamps and sorts tasks chronologically (`Creation Date` ascending by default, or descending via `sort_descending`).
3. **Flexible Output & Storage Modes**:
   - **CSV File (`mode = "file"` or `"csv"`)**: Appends filtered and sorted tasks to a local CSV file (`filelist` in config).
   - **SurrealDB (`mode = "db"` or `"surrealdb"`)**: Writes tasks to the `task` table in SurrealDB.
   - **Direct gRPC Response (`mode = "direct"` or `"grpc"`)**: Returns the tasks directly in the `ListResponse.tasks` field without writing to disk or database.
4. **Task Remediation Actions (`retry` & `manual_complete`)**:
   - Calls `PUT <baseurl><urlput>/{taskid}` (e.g., `/iam/governance/selfservice/api/v1/provtasks/{taskid}`) with `X-Requested-By: rust` and Basic Auth:
     - **`retry`**: sends `{"action": "retry"}`
     - **`manual_complete`**: sends `{"action": "manualComplete"}`
   - Can process tasks sequentially from the CSV file (removing each row as it is processed), from SurrealDB (ordered by oldest creation date first and deleting each record after processing), or directly from a list of `task_ids` passed in the gRPC request.

---

## Project Structure

```text
requestsautomation/
├── build.rs                 # Compiles proto/usr.proto and generates reflection descriptor
├── Cargo.toml               # Dependencies (tonic, prost, polars, reqwest, surrealdb, etc.)
├── config/
│   ├── default.toml         # Base settings (gRPC server bind address, SurrealDB config)
│   ├── development.toml     # OIM REST API credentials, endpoints, filters, timeouts
│   └── production.toml      # Production overrides
├── grpcurl/
│   └── commands.http        # Ready-to-use gRPC request examples
├── proto/
│   └── usr.proto            # Protobuf service & message definitions
└── src/
    ├── main.rs              # Application entrypoint & Tonic gRPC server setup
    ├── config.rs            # Layered TOML + environment configuration loader
    ├── grpcserver.rs        # gRPC User service implementation
    ├── datapolars.rs        # Polars DataFrame construction, filtering & sorting
    ├── dataendpoint.rs      # gRPC action enum to OIM payload mapper
    ├── file.rs              # CSV reading, writing, and queue pop operations
    ├── model.rs             # Serde models for OIM REST API responses
    ├── types.rs             # Action enum ("retry", "manualComplete") & request payload
    ├── error.rs             # Unified CliError and tonic::Status conversions
    ├── db/                  # SurrealDB client and record types
    └── http/                # Reqwest HTTP client, OIM pagination & filter builder
```

---

## Configuration

Configuration is loaded in order from:
1. `config/default.toml`
2. `config/<RUN_MODE>.toml` (defaults to `config/development.toml`)
3. `config/local.toml` (optional, untracked)
4. Environment variables prefixed with `APP_` (using `__` to separate nested sections from keys), plus `RUN_MODE` and `LOGLEVEL`

> **Naming rule:** use `APP_` followed by the TOML section, a **double underscore (`__`)**, and the key name (e.g. `APP_GRPC__PASSWORD`, not `APP_GRPC_PASSWORD`). Single underscores remain part of snake_case names such as `GRPC_SERVER` and `ACCEPT_INVALID_CERTS`.

### Environment Variables

| Variable | TOML Key | Description |
| --- | --- | --- |
| `RUN_MODE` | — | Selects `config/<RUN_MODE>.toml` (defaults to `development`) |
| `LOGLEVEL` | `loglevel` | Overrides runtime log level (`ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE`) |
| `APP_DB` | `db` | Enable SurrealDB persistence (`true` / `false`) |
| `APP_LOGLEVEL` | `loglevel` | Default log level when `LOGLEVEL` is unset |
| `APP_GRPC__USERNAME` | `grpc.username` | OIM Basic Auth username |
| `APP_GRPC__PASSWORD` | `grpc.password` | OIM Basic Auth password (store in a Secret) |
| `APP_GRPC__BASEURL` | `grpc.baseurl` | OIM base URL (e.g. `https://oim.example.com:14000`) |
| `APP_GRPC__URLPUT` | `grpc.urlput` | OIM provisioning tasks path (e.g. `/iam/governance/selfservice/api/v1/provtasks`) |
| `APP_GRPC__URLGET` | `grpc.urlget` | Optional default query suffix (e.g. `?q=...`) |
| `APP_GRPC__ENTRIES` | `grpc.entries` | Maximum number of paginated pages to fetch |
| `APP_GRPC__FILTER1` | `grpc.filter1` | Default object/application name filter |
| `APP_GRPC__FILTER2` | `grpc.filter2` | Default task name filter |
| `APP_GRPC__CHECKMODE` | `grpc.checkmode` | Dry-run mode when `true` (skips remediation PUT calls) |
| `APP_GRPC__FILELIST` | `grpc.filelist` | Path to local CSV queue file |
| `APP_GRPC__TIMEOUT` | `grpc.timeout` | HTTP request timeout in seconds |
| `APP_GRPC__SLEEP` | `grpc.sleep` | Delay between remediation requests in milliseconds |
| `APP_GRPC__ACCEPT_INVALID_CERTS` | `grpc.accept_invalid_certs` | Accept self-signed TLS certs (`true` by default; set `false` for strict TLS) |
| `APP_GRPC_SERVER__HOST` | `grpc_server.host` | gRPC server bind host (e.g. `0.0.0.0`) |
| `APP_GRPC_SERVER__PORT` | `grpc_server.port` | gRPC server bind port (e.g. `50051`) |
| `APP_DATABASE__URL` | `database.url` | SurrealDB endpoint URL |
| `APP_DATABASE__USER` | `database.user` | SurrealDB username |
| `APP_DATABASE__PASSWORD` | `database.password` | SurrealDB password (store in a Secret) |
| `APP_DATABASE__NAMESPACE` | `database.namespace` | SurrealDB namespace |
| `APP_DATABASE__DATABASE` | `database.database` | SurrealDB database name |

> **Note:** `config/production.toml` is empty by default. When running with `RUN_MODE=production`, provide all required `[grpc]` settings via `APP_GRPC__*` environment variables or by mounting `config/local.toml`. Complex nested values like `grpc.urlfilter` are best set in a mounted TOML file (`config/local.toml`) or passed per-request via gRPC.

### Kubernetes Configuration (`Secret` & `Deployment`)

#### 1. Secret (credentials)
```yaml
apiVersion: v1
kind: Secret
metadata:
  name: oim-automation-secret
type: Opaque
stringData:
  APP_GRPC__USERNAME: "xelsysadm"
  APP_GRPC__PASSWORD: "replace-with-oim-password"
  APP_DATABASE__USER: "admin"
  APP_DATABASE__PASSWORD: "replace-with-db-password"
```

#### 2. ConfigMap (non-secret settings and optional `local.toml`)
```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: oim-automation-config
data:
  RUN_MODE: "production"
  LOGLEVEL: "INFO"
  APP_DB: "false"
  APP_GRPC__BASEURL: "https://oim.example.com:14000"
  APP_GRPC__URLPUT: "/iam/governance/selfservice/api/v1/provtasks"
  APP_GRPC__URLGET: "?q=Process::Instance.Task::Details.Status+eq+Rejected"
  APP_GRPC__ENTRIES: "10"
  APP_GRPC__FILTER1: "AD User"
  APP_GRPC__FILTER2: "Update"
  APP_GRPC__CHECKMODE: "false"
  APP_GRPC__FILELIST: "/tmp/tasks.csv"
  APP_GRPC__TIMEOUT: "30"
  APP_GRPC__SLEEP: "1000"
  APP_GRPC__ACCEPT_INVALID_CERTS: "false"
  APP_GRPC_SERVER__HOST: "0.0.0.0"
  APP_GRPC_SERVER__PORT: "50051"
  APP_DATABASE__URL: "127.0.0.1:8000"
  APP_DATABASE__NAMESPACE: "prod"
  APP_DATABASE__DATABASE: "tasks"
  # Optional TOML override (e.g. for nested urlfilter lists)
  local.toml: |
    [grpc]
    urlfilter = [
      ["Objects.Name", ["AD User", "OID User"]],
      ["Process::Definition.Tasks.Task::Name", ["Create User", "Update User"]]
    ]
```

#### 3. Deployment
```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: requestsautomation
spec:
  replicas: 1
  selector:
    matchLabels:
      app: requestsautomation
  template:
    metadata:
      labels:
        app: requestsautomation
    spec:
      containers:
        - name: requestsautomation
          image: raynkami/rust.auto:latest
          ports:
            - containerPort: 50051
              name: grpc
          envFrom:
            - configMapRef:
                name: oim-automation-config
            - secretRef:
                name: oim-automation-secret
          # Or inject individual secret keys explicitly:
          # env:
          #   - name: APP_GRPC__PASSWORD
          #     valueFrom:
          #       secretKeyRef:
          #         name: oim-automation-secret
          #         key: APP_GRPC__PASSWORD
          # Optional: mount local.toml if you use urlfilter in the ConfigMap
          volumeMounts:
            - name: local-config
              mountPath: /app/config/local.toml
              subPath: local.toml
              readOnly: true
      volumes:
        - name: local-config
          configMap:
            name: oim-automation-config
            items:
              - key: local.toml
                path: local.toml
```

### Example `config/default.toml`
```toml
db = false
loglevel = "DEBUG"

[grpc_server]
port = "50051"
host = "0.0.0.0"

[database]
user = "admin"
password = ""
url = "127.0.0.1:8000"
namespace = "test"
database = "test"
```

### Example `config/development.toml`
```toml
[grpc]
username = "xelsysadm"
password = "password"
baseurl = "https://oim.example.com:14000"
urlput = "/iam/governance/selfservice/api/v1/provtasks"
urlget = "?q=Process::Instance.Task::Details.Status+eq+Rejected"
urlfilter = [
  ["Objects.Name", ["AD User", "OID User"]],
  ["Process::Definition.Tasks.Task::Name", ["Create User", "Update User"]]
]
checkmode = false
entries = 10
filter1 = "AD User"
filter2 = "Update"
filelist = "path4.csv"
timeout = 30
sleep = 1000
accept_invalid_certs = true
```

---

## Running the Service

```bash
# Run in development mode (default)
cargo run

# Run with custom log level
LOGLEVEL=INFO cargo run
```

The gRPC server listens on `0.0.0.0:50051` by default and exposes **gRPC Server Reflection (v1)** so tools like `grpcurl`, Postman, Bruno, or `solid.grpcfront` can discover services automatically.

---

## gRPC API Usage (`grpcurl`)

### 1. List Available Services & Methods
```bash
grpcurl -plaintext localhost:50051 list
grpcurl -plaintext localhost:50051 list requestsautomation.User
```

### 2. Fetch, Filter & Sort Failed Tasks (`ProvTasksList` / `GenList`)

#### A. Return Tasks Directly via gRPC (`mode: "direct"`)
```bash
grpcurl -plaintext -d '{
  "urlget": "?q=Process::Instance.Task::Details.Status+eq+Rejected",
  "urlfilter": {
    "Objects.Name": { "values": ["AD User", "OID User"] },
    "Process::Definition.Tasks.Task::Name": { "values": ["Create User", "Update User"] }
  },
  "mode": "direct",
  "filter_object": "AD User",
  "filter_task": "Update",
  "sort_descending": false,
  "limit": 50
}' localhost:50051 requestsautomation.User/ProvTasksList
```

This generates paginated OIM REST requests matching [`GET /provtasks`](https://docs.oracle.com/en/middleware/idm/identity-governance/12.2.1.4/oimss/op-provtasks-get.html) (one per filter combination, sorted by key), for example:
```http
GET /iam/governance/selfservice/api/v1/provtasks?q=Process::Instance.Task::Details.Status+eq+Rejected AND Objects.Name+eq+AD User AND Process::Definition.Tasks.Task::Name+eq+Create User HTTP/1.1
Host: oim.example.com:14000
Accept: application/json
Content-Type: application/json
Authorization: Basic <base64(username:password)>
```

#### B. Save Tasks to CSV File (`mode: "file"`)
```bash
grpcurl -plaintext -d '{
  "urlget": "?q=Process::Instance.Task::Details.Status+eq+Rejected",
  "urlfilter": {
    "Objects.Name": { "values": ["AD User"] }
  },
  "mode": "file"
}' localhost:50051 requestsautomation.User/ProvTasksList
```

#### C. Save Tasks to SurrealDB (`mode: "db"`)
Requires `db = true` in `config/default.toml` (or `APP_DB=true`).
```bash
grpcurl -plaintext -d '{
  "urlfilter": {
    "Objects.Name": { "values": ["AD User"] },
    "Process::Instance.Task::Details.Status": { "values": ["Rejected"] }
  },
  "mode": "db"
}' localhost:50051 requestsautomation.User/ProvTasksList
```

---

### 3. Execute Task Actions (`ProvAction`: `retry` or `manual_complete`)

#### A. Retry Tasks from CSV File or SurrealDB
Sends `PUT /iam/governance/selfservice/api/v1/provtasks/{taskid}` with `{"action": "retry"}`:
```bash
grpcurl -plaintext -d '{
  "action": "retry",
  "mode": "file"
}' localhost:50051 requestsautomation.User/ProvAction
```

#### B. Manually Complete Tasks from CSV File or SurrealDB
Sends `PUT /iam/governance/selfservice/api/v1/provtasks/{taskid}` with `{"action": "manualComplete"}`:
```bash
grpcurl -plaintext -d '{
  "action": "manual_complete",
  "mode": "file"
}' localhost:50051 requestsautomation.User/ProvAction
```

#### C. Retry or Manually Complete Specific Task IDs Directly
```bash
grpcurl -plaintext -d '{
  "action": "manual_complete",
  "mode": "direct",
  "task_ids": ["622483", "622484"]
}' localhost:50051 requestsautomation.User/ProvAction
```

---

### 4. Monitor Queued Tasks via gRPC Stream (`WatchTasks`)

Open one terminal to watch the queue while `ProvTasksList` or `ProvAction` runs in another:

#### A. Stream CSV Queue Until Empty (`mode: "file"`)
```bash
grpcurl -plaintext -d '{
  "mode": "file",
  "stop_when_empty": true
}' localhost:50051 requestsautomation.User/WatchTasks
```

#### B. Stream SurrealDB Queue (`mode: "db"`)
Requires `db = true` in `config/default.toml` (or `APP_DB=true`).
```bash
grpcurl -plaintext -d '{
  "mode": "db",
  "limit": 50,
  "poll_interval_ms": 1000
}' localhost:50051 requestsautomation.User/WatchTasks
```

#### C. Lightweight Count-Only Monitoring (`omit_tasks: true`)
```bash
grpcurl -plaintext -d '{
  "mode": "file",
  "omit_tasks": true,
  "poll_interval_ms": 500
}' localhost:50051 requestsautomation.User/WatchTasks
```

> **How updates work:** `WatchTasks` immediately emits the current snapshot, pushes updates instantly after in-process mutations (`ProvTasksList`, `ProvAction`, `DbDelete`), and falls back to polling every `poll_interval_ms` (default `1000` ms, minimum `100` ms) to catch external file or database changes. Identical consecutive snapshots are suppressed.

---

### 5. Utility Endpoints

- **Check OIM Endpoint Connectivity (`CheckCon`)**:
  ```bash
  grpcurl -plaintext -d '{"id": "default"}' localhost:50051 requestsautomation.User/CheckCon
  ```
- **Reload Configuration & Database Connection (`ConfReload`)**:
  ```bash
  grpcurl -plaintext -d '{"id": "default"}' localhost:50051 requestsautomation.User/ConfReload
  ```
- **Clear Stored Tasks (`DbDelete` - deletes all rows in SurrealDB `task` table or removes the CSV file)**:
  ```bash
  grpcurl -plaintext -d '{"id": "default"}' localhost:50051 requestsautomation.User/DbDelete
  ```
