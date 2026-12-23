use std::{collections::HashMap, sync::Arc, time::Duration};

use chrono::{DateTime, NaiveDateTime, Utc};
use polars::{
    datatypes::{AnyValue, TimeUnit},
    frame::DataFrame,
};
use prost_types::Timestamp;
use tokio::sync::{Mutex, RwLock, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, info, warn};

use crate::{
    config::{AppConfig, Settings},
    dataendpoint::action_mapper,
    datapolars,
    db::{service::DBService, types::Task},
    error::CliError,
    file::{append_tasks_to_csv, load_csv_snapshot, load_task_keys, pop_first_csv_row},
    http::{
        client::rest_client,
        httprequests::{self, build_query_url, resolve_url_filters},
    },
    model::Task as OimTask,
    types::ProvActionPayload,
};

use proto::user_server::User;

#[allow(clippy::all, clippy::pedantic)]
pub mod proto {
    tonic::include_proto!("requestsautomation");

    pub const FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("user_descriptor");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageMode {
    Direct,
    Database,
    File,
}

impl StorageMode {
    /// Resolves a gRPC request `mode` string into a [`StorageMode`].
    ///
    /// An empty or whitespace-only string falls back to `Database` when `default_db` is `true`,
    /// or `File` otherwise. Any non-empty unrecognized value returns [`CliError::InvalidArgument`].
    ///
    /// # Errors
    ///
    /// Returns [`CliError::InvalidArgument`] if `mode` is non-empty and not a recognized alias.
    pub fn from_request(mode: &str, default_db: bool) -> Result<Self, CliError> {
        let normalized = mode.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "" => Ok(if default_db {
                Self::Database
            } else {
                Self::File
            }),
            "direct" | "now" | "return" | "grpc" => Ok(Self::Direct),
            "db" | "database" | "surreal" | "surrealdb" => Ok(Self::Database),
            "csv" | "file" => Ok(Self::File),
            _ => Err(CliError::InvalidArgument(format!(
                "Unknown storage mode: '{mode}'"
            ))),
        }
    }
}

#[derive(Debug)]
struct ServiceState {
    settings: Settings,
    http_client: reqwest::Client,
}

#[derive(Debug, Clone)]
pub struct UserService {
    state: Arc<RwLock<ServiceState>>,
    db: Arc<Mutex<Option<DBService>>>,
    file_lock: Arc<Mutex<()>>,
    queue_notify: Arc<watch::Sender<u64>>,
}

impl UserService {
    async fn get_state(&self) -> (Settings, reqwest::Client) {
        debug!("Reading configuration and HTTP client from state");
        let guard = self.state.read().await;
        (guard.settings.clone(), guard.http_client.clone())
    }

    fn notify_queue_changed(&self) {
        self.queue_notify.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Initializes the gRPC [`UserService`] with a pooled HTTP client and optional `SurrealDB` connection.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Http`] if building the HTTP client fails, or [`CliError::Database`]
    /// if database persistence is enabled and connecting fails.
    pub async fn new(conf: Settings) -> Result<Self, CliError> {
        let http_client = rest_client(conf.grpc.timeout, conf.grpc.accept_invalid_certs)?;
        let db = if conf.db {
            info!("Database persistence enabled");
            Some(DBService::new(conf.database.clone()).await?)
        } else {
            info!("Database persistence disabled (defaulting to CSV/direct mode)");
            None
        };
        let (queue_tx, _rx) = watch::channel(0_u64);

        Ok(Self {
            state: Arc::new(RwLock::new(ServiceState {
                settings: conf,
                http_client,
            })),
            db: Arc::new(Mutex::new(db)),
            file_lock: Arc::new(Mutex::new(())),
            queue_notify: Arc::new(queue_tx),
        })
    }
}

fn current_timestamp() -> Timestamp {
    let now = Utc::now();
    Timestamp {
        seconds: now.timestamp(),
        nanos: i32::try_from(now.timestamp_subsec_nanos()).unwrap_or(0),
    }
}

fn truncate_preview(body: &str, max_bytes: usize) -> String {
    if body.len() <= max_bytes {
        return body.to_string();
    }
    let end = body.floor_char_boundary(max_bytes);
    format!("{}...", &body[..end])
}

fn anyvalue_to_clean_string(val: &AnyValue<'_>) -> String {
    match val {
        AnyValue::String(s) => (*s).to_string(),
        AnyValue::StringOwned(s) => s.to_string(),
        AnyValue::Datetime(ts, TimeUnit::Milliseconds, _) => DateTime::from_timestamp_millis(*ts)
            .map_or_else(|| val.to_string(), |dt| dt.to_rfc3339()),
        AnyValue::Null => String::new(),
        other => other.to_string().trim_matches('"').to_string(),
    }
}

fn anyvalue_to_utc_datetime(val: &AnyValue<'_>) -> DateTime<Utc> {
    if let AnyValue::Datetime(ts, TimeUnit::Milliseconds, _) = val
        && let Some(dt) = DateTime::from_timestamp_millis(*ts)
    {
        return dt;
    }

    let raw = anyvalue_to_clean_string(val);
    if let Ok(dt) = DateTime::parse_from_rfc3339(&raw) {
        return dt.with_timezone(&Utc);
    }
    let with_z = format!("{raw}Z");
    if let Ok(dt) = with_z.parse::<DateTime<Utc>>() {
        return dt;
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(&raw, "%Y-%m-%d %H:%M:%S%.f") {
        return naive.and_utc();
    }
    Utc::now()
}

fn dataframe_to_proto_tasks(df: &DataFrame) -> Vec<proto::TaskDetails> {
    let mut tasks = Vec::with_capacity(df.height());
    for idx in 0..df.height() {
        if let Ok(row) = df.get_row(idx) {
            let vals = &row.0;
            tasks.push(proto::TaskDetails {
                creation_date: anyvalue_to_clean_string(&vals[0]),
                object_name: anyvalue_to_clean_string(&vals[1]),
                key: anyvalue_to_clean_string(&vals[2]),
                task_name: anyvalue_to_clean_string(&vals[3]),
                target_user: anyvalue_to_clean_string(&vals[4]),
            });
        }
    }
    tasks
}

fn dataframe_to_db_tasks(df: &DataFrame) -> Vec<Task> {
    let mut tasks = Vec::with_capacity(df.height());
    for idx in 0..df.height() {
        if let Ok(row) = df.get_row(idx) {
            let vals = &row.0;
            tasks.push(Task {
                id: None,
                process_instance_task_information_creation_date: anyvalue_to_utc_datetime(&vals[0]),
                objects_name: anyvalue_to_clean_string(&vals[1]),
                process_instance_task_details_key: anyvalue_to_clean_string(&vals[2]),
                process_definition_tasks_task_name: anyvalue_to_clean_string(&vals[3]),
                process_instance_task_information_target_user: anyvalue_to_clean_string(&vals[4]),
            });
        }
    }
    tasks
}

async fn process_tasks_df(
    data: Vec<OimTask>,
    filter_object: String,
    filter_task: String,
    sort_descending: bool,
) -> Result<DataFrame, CliError> {
    tokio::task::spawn_blocking(move || {
        let df = datapolars::tasks_to_dataframe(&data)?;
        let out =
            datapolars::filter_and_sort_tasks(df, &filter_object, &filter_task, sort_descending)?;
        Ok(out)
    })
    .await
    .map_err(|e| CliError::Internal(format!("Task processing join error: {e}")))?
}

async fn run_blocking<T, F>(task: F) -> Result<T, CliError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, CliError> + Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|e| CliError::Internal(format!("Blocking task join error: {e}")))?
}

async fn perform_task_action(
    client: &reqwest::Client,
    conf: &AppConfig,
    id: &str,
    action: &ProvActionPayload,
    tasks_processed: &mut HashMap<String, proto::Task>,
) {
    let puturl = format!("{}{}/{}", conf.baseurl, conf.urlput, id);
    debug!("Id: {id} PutUrl: {puturl} Action: {:?}", action);

    let mut attempt = 0;
    let mut succeeded = false;

    while attempt < 3 && !succeeded {
        attempt += 1;
        info!(
            "Executing action '{}' on task {id} (attempt {attempt})",
            action.action
        );

        match httprequests::retrycall(client, &puturl, action, &conf.username, &conf.password).await
        {
            Ok(response) => {
                let status = response.status();
                succeeded = status.is_success();
                info!("Task {id} HTTP status: {}", status.as_u16());
                tasks_processed.insert(
                    id.to_string(),
                    proto::Task {
                        id: id.to_string(),
                        status: status.to_string(),
                    },
                );
                if !succeeded {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
            Err(e) => {
                warn!("Action '{}' failed for task {id}: {e}", action.action);
                tasks_processed.insert(
                    id.to_string(),
                    proto::Task {
                        id: id.to_string(),
                        status: format!("ERROR: {e}"),
                    },
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

impl UserService {
    async fn persist_tasks(
        &self,
        storage_mode: StorageMode,
        path: &str,
        out: DataFrame,
        response_tasks: &mut Vec<proto::TaskDetails>,
    ) -> Result<(), CliError> {
        let num_rows = out.height();
        match storage_mode {
            StorageMode::Direct => {
                response_tasks.extend(dataframe_to_proto_tasks(&out));
            }
            StorageMode::File => {
                info!("Writing {num_rows} tasks to CSV file '{path}'");
                let path_clone = path.to_string();
                let _file_guard = self.file_lock.lock().await;
                run_blocking(move || append_tasks_to_csv(&path_clone, out)).await?;
                self.notify_queue_changed();
            }
            StorageMode::Database => {
                info!("Writing {num_rows} tasks to SurrealDB");
                let db_rows = dataframe_to_db_tasks(&out);
                let db_guard = self.db.lock().await;
                let db = db_guard.as_ref().ok_or_else(|| {
                    CliError::FailedPrecondition("Database is not initialized".into())
                })?;
                for task_row in db_rows {
                    db.db_create_entry(task_row).await?;
                }
                drop(db_guard);
                self.notify_queue_changed();
            }
        }
        Ok(())
    }

    async fn count_stored_tasks(
        &self,
        storage_mode: StorageMode,
        path: &str,
        response_tasks_len: usize,
    ) -> Result<i32, CliError> {
        match storage_mode {
            StorageMode::Direct => Ok(i32::try_from(response_tasks_len).unwrap_or(i32::MAX)),
            StorageMode::Database => {
                let db_guard = self.db.lock().await;
                let db = db_guard.as_ref().ok_or_else(|| {
                    CliError::FailedPrecondition("Database is not initialized".into())
                })?;
                db.db_count_tasks().await
            }
            StorageMode::File => {
                let path_clone = path.to_string();
                let _file_guard = self.file_lock.lock().await;
                let keys = run_blocking(move || load_task_keys(&path_clone)).await?;
                Ok(i32::try_from(keys.len()).unwrap_or(i32::MAX))
            }
        }
    }

    async fn process_file_actions(
        &self,
        client: &reqwest::Client,
        conf: &AppConfig,
        path: &str,
        action_payload: &ProvActionPayload,
        tasks_processed: &mut HashMap<String, proto::Task>,
    ) -> Result<(), CliError> {
        let task_keys = {
            let path_clone = path.to_string();
            let _file_guard = self.file_lock.lock().await;
            run_blocking(move || load_task_keys(&path_clone)).await?
        };

        for id in task_keys {
            if conf.checkmode {
                break;
            }
            perform_task_action(client, conf, &id, action_payload, tasks_processed).await;
            {
                let path_clone = path.to_string();
                let _file_guard = self.file_lock.lock().await;
                run_blocking(move || pop_first_csv_row(&path_clone)).await?;
            }
            self.notify_queue_changed();
            if conf.sleep > 0 {
                tokio::time::sleep(Duration::from_millis(conf.sleep)).await;
            }
        }
        Ok(())
    }

    async fn process_db_actions(
        &self,
        client: &reqwest::Client,
        conf: &AppConfig,
        action_payload: &ProvActionPayload,
        tasks_processed: &mut HashMap<String, proto::Task>,
    ) -> Result<(), CliError> {
        {
            let db_guard = self.db.lock().await;
            if db_guard.is_none() {
                return Err(CliError::FailedPrecondition(
                    "Database mode requested, but database is not enabled in settings".into(),
                ));
            }
        }

        loop {
            if conf.checkmode {
                break;
            }

            let next_task = {
                let db_guard = self.db.lock().await;
                let db = db_guard.as_ref().ok_or_else(|| {
                    CliError::FailedPrecondition("Database is not initialized".into())
                })?;
                match db.db_get_first_row().await {
                    Ok(task) => Some(task),
                    Err(CliError::EntityNotFound { .. }) => None,
                    Err(e) => return Err(e),
                }
            };

            let Some(task) = next_task else {
                break;
            };

            let task_id = task.process_instance_task_details_key;
            let entry_id = task.id.ok_or_else(|| {
                CliError::Internal("Task from SurrealDB missing RecordId".to_string())
            })?;

            perform_task_action(client, conf, &task_id, action_payload, tasks_processed).await;

            {
                let db_guard = self.db.lock().await;
                let db = db_guard.as_ref().ok_or_else(|| {
                    CliError::FailedPrecondition("Database is not initialized".into())
                })?;
                db.db_delete_by_id(entry_id).await?;
            }
            self.notify_queue_changed();

            if conf.sleep > 0 {
                tokio::time::sleep(Duration::from_millis(conf.sleep)).await;
            }
        }
        Ok(())
    }

    async fn read_queue_snapshot(
        &self,
        storage_mode: StorageMode,
        limit: Option<usize>,
        omit_tasks: bool,
    ) -> Result<proto::TasksSnapshot, CliError> {
        let time = Some(current_timestamp());
        match storage_mode {
            StorageMode::File => {
                let (settings, _) = self.get_state().await;
                let path = settings.grpc.filelist;
                let snap = {
                    let _file_guard = self.file_lock.lock().await;
                    run_blocking(move || load_csv_snapshot(&path, limit, omit_tasks)).await?
                };
                let tasks = snap
                    .tasks
                    .into_iter()
                    .map(|row| proto::TaskDetails {
                        key: row.key,
                        object_name: row.object_name,
                        task_name: row.task_name,
                        target_user: row.target_user,
                        creation_date: row.creation_date,
                    })
                    .collect();
                Ok(proto::TasksSnapshot {
                    time,
                    remaining_count: i32::try_from(snap.total_count).unwrap_or(i32::MAX),
                    source: "file".to_string(),
                    tasks,
                })
            }
            StorageMode::Database => {
                let (remaining_count, tasks) = {
                    let db_guard = self.db.lock().await;
                    let db = db_guard.as_ref().ok_or_else(|| {
                        CliError::FailedPrecondition("Database is not initialized".into())
                    })?;
                    let count = db.db_count_tasks().await?;
                    let rows = if omit_tasks || count == 0 {
                        Vec::new()
                    } else {
                        let db_limit = limit.and_then(|n| i32::try_from(n).ok());
                        db.db_list_tasks(db_limit).await?
                    };
                    (count, rows)
                };
                let proto_tasks = tasks
                    .into_iter()
                    .map(|task| proto::TaskDetails {
                        key: task.process_instance_task_details_key,
                        object_name: task.objects_name,
                        task_name: task.process_definition_tasks_task_name,
                        target_user: task.process_instance_task_information_target_user,
                        creation_date: task
                            .process_instance_task_information_creation_date
                            .to_rfc3339(),
                    })
                    .collect();
                Ok(proto::TasksSnapshot {
                    time,
                    remaining_count,
                    source: "db".to_string(),
                    tasks: proto_tasks,
                })
            }
            StorageMode::Direct => Err(CliError::InvalidArgument(
                "WatchTasks only supports 'file' or 'db' mode".into(),
            )),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_watch_loop(
    service: UserService,
    storage_mode: StorageMode,
    poll_interval: Duration,
    limit: Option<usize>,
    stop_when_empty: bool,
    omit_tasks: bool,
    mut change_rx: watch::Receiver<u64>,
    tx: mpsc::Sender<Result<proto::TasksSnapshot, tonic::Status>>,
) {
    let mut last_state: Option<(i32, Vec<proto::TaskDetails>)> = None;

    loop {
        // Mark the current notification version before reading so mutations during I/O re-trigger.
        let _ = change_rx.borrow_and_update();

        match service
            .read_queue_snapshot(storage_mode, limit, omit_tasks)
            .await
        {
            Err(err) => {
                let _ = tx.send(Err(err.into())).await;
                break;
            }
            Ok(snapshot) => {
                let current_state = (snapshot.remaining_count, snapshot.tasks.clone());
                let is_empty = snapshot.remaining_count == 0;
                if last_state.as_ref() != Some(&current_state) {
                    last_state = Some(current_state);
                    if tx.send(Ok(snapshot)).await.is_err() {
                        break;
                    }
                }
                if stop_when_empty && is_empty {
                    break;
                }
            }
        }

        tokio::select! {
            () = tx.closed() => break,
            res = change_rx.changed() => {
                if res.is_err() {
                    break;
                }
            }
            () = tokio::time::sleep(poll_interval) => {}
        }
    }
}

#[tonic::async_trait]
impl User for UserService {
    type WatchTasksStream = ReceiverStream<Result<proto::TasksSnapshot, tonic::Status>>;
    async fn conf_reload(
        &self,
        _request: tonic::Request<proto::UserRequest>,
    ) -> Result<tonic::Response<proto::ConfigResponse>, tonic::Status> {
        let conf = Settings::new().map_err(CliError::from)?;
        let http_client = rest_client(conf.grpc.timeout, conf.grpc.accept_invalid_certs)?;

        let db_status = {
            let mut db_guard = self.db.lock().await;
            if conf.db {
                if let Some(db) = db_guard.as_mut() {
                    db.db_reload(conf.database.clone()).await?;
                    "Database connection reloaded successfully"
                } else {
                    *db_guard = Some(DBService::new(conf.database.clone()).await?);
                    "Database connection initialized successfully"
                }
            } else {
                *db_guard = None;
                "Database disabled"
            }
        };

        {
            let mut state_guard = self.state.write().await;
            *state_guard = ServiceState {
                settings: conf,
                http_client,
            };
        }

        Ok(tonic::Response::new(proto::ConfigResponse {
            result: format!("Reload successful. Status: {db_status}"),
        }))
    }

    async fn check_con(
        &self,
        _request: tonic::Request<proto::UserRequest>,
    ) -> Result<tonic::Response<proto::ConfigResponse>, tonic::Status> {
        let (settings, client) = self.get_state().await;
        let url = format!("{}{}", settings.grpc.baseurl, settings.grpc.urlput);
        let response = client
            .get(&url)
            .basic_auth(&settings.grpc.username, Some(&settings.grpc.password))
            .send()
            .await
            .map_err(CliError::from)?;

        let status_code = response.status();
        let status_text = if status_code.is_success() {
            "SUCCESS"
        } else {
            "FAILED"
        };
        let body = response
            .text()
            .await
            .unwrap_or_else(|e| format!("Failed to read response body: {e:?}"));

        let body_preview = truncate_preview(&body, 500);
        let result_message = format!(
            "Connection Status: {status_text}\nURL Checked: {url}\nHTTP Status Code: {}\nResponse Body Preview:\n{body_preview}",
            status_code.as_u16()
        );

        Ok(tonic::Response::new(proto::ConfigResponse {
            result: result_message,
        }))
    }

    async fn gen_list(
        &self,
        request: tonic::Request<proto::FilterRequest>,
    ) -> Result<tonic::Response<proto::ListResponse>, tonic::Status> {
        self.prov_tasks_list(request).await
    }

    async fn db_delete(
        &self,
        _request: tonic::Request<proto::UserRequest>,
    ) -> Result<tonic::Response<proto::UserResponse>, tonic::Status> {
        let (settings, _) = self.get_state().await;

        if settings.db {
            let db_guard = self.db.lock().await;
            let db = db_guard.as_ref().ok_or_else(|| {
                CliError::FailedPrecondition("Database is not initialized".into())
            })?;
            let deleted = db.db_delete_all("task").await?;
            drop(db_guard);
            self.notify_queue_changed();
            let count = i64::try_from(deleted.len()).unwrap_or(i64::MAX);
            return Ok(tonic::Response::new(proto::UserResponse { result: count }));
        }

        let file = settings.grpc.filelist;
        let _file_guard = self.file_lock.lock().await;
        if tokio::fs::try_exists(&file).await.map_err(CliError::from)? {
            tokio::fs::remove_file(&file)
                .await
                .map_err(CliError::from)?;
            info!("CSV file '{file}' deleted");
            self.notify_queue_changed();
        }

        Ok(tonic::Response::new(proto::UserResponse { result: 1 }))
    }

    async fn prov_tasks_list(
        &self,
        request: tonic::Request<proto::FilterRequest>,
    ) -> Result<tonic::Response<proto::ListResponse>, tonic::Status> {
        let req = request.into_inner();
        info!("ProvTasksList Request: {:?}", req);

        if req.limit < 0 {
            return Err(CliError::InvalidArgument(format!(
                "limit must be non-negative, got {}",
                req.limit
            ))
            .into());
        }

        let (settings, client) = self.get_state().await;
        let conf = settings.grpc;
        let path = conf.filelist.clone();

        let storage_mode = StorageMode::from_request(&req.mode, settings.db)?;
        if storage_mode == StorageMode::Database {
            let db_guard = self.db.lock().await;
            if db_guard.is_none() {
                return Err(CliError::FailedPrecondition(
                    "Database mode requested, but database is not enabled in settings".into(),
                )
                .into());
            }
        }

        let limit = req.limit;
        let urlget = if req.urlget.is_empty() {
            conf.urlget.clone().unwrap_or_default()
        } else {
            req.urlget
        };
        let filter_object = if req.filter_object.is_empty() {
            conf.filter1.clone()
        } else {
            req.filter_object
        };
        let filter_task = if req.filter_task.is_empty() {
            conf.filter2.clone()
        } else {
            req.filter_task
        };

        let urllist = resolve_url_filters(&req.urlfilter, conf.urlfilter.as_deref());
        let geturl = format!("{}{}{}", conf.baseurl, conf.urlput, urlget);
        debug!("Expanded filter queries: {:?}", urllist);

        let mut tasks_written: i32 = 0;
        let mut response_tasks = Vec::new();

        for buildurl in urllist {
            if limit > 0 && tasks_written >= limit {
                break;
            }

            let newurl = build_query_url(&geturl, &buildurl);
            debug!("Generated OIM Request URL: {}", newurl);

            let data = httprequests::get_data(
                &client,
                &newurl,
                &conf.username,
                &conf.password,
                conf.entries,
            )
            .await?;

            let mut out = process_tasks_df(
                data,
                filter_object.clone(),
                filter_task.clone(),
                req.sort_descending,
            )
            .await?;

            if limit > 0 {
                let remaining = usize::try_from(limit - tasks_written).unwrap_or(0);
                if out.height() > remaining {
                    out = out.slice(0, remaining);
                }
            }
            let num_rows = out.height();
            self.persist_tasks(storage_mode, &path, out, &mut response_tasks)
                .await?;

            let added = i32::try_from(num_rows).unwrap_or(i32::MAX);
            tasks_written = tasks_written.saturating_add(added);
        }

        let timestamp = current_timestamp();

        let count = self
            .count_stored_tasks(storage_mode, &path, response_tasks.len())
            .await?;

        Ok(tonic::Response::new(proto::ListResponse {
            result: count,
            time: Some(timestamp),
            message: String::from("List generated successfully"),
            tasks: response_tasks,
        }))
    }

    async fn prov_action(
        &self,
        request: tonic::Request<proto::ProvActionRequest>,
    ) -> Result<tonic::Response<proto::Dictionary>, tonic::Status> {
        let req = request.into_inner();
        let action_payload = action_mapper(&req)?;

        let (settings, client) = self.get_state().await;
        let conf = &settings.grpc;
        let path = conf.filelist.clone();
        let storage_mode = StorageMode::from_request(&req.mode, settings.db)?;

        info!(
            "ProvAction requested: action='{}', mode='{}', direct_ids={:?}",
            action_payload.action, req.mode, req.task_ids
        );

        let mut tasks_processed: HashMap<String, proto::Task> = HashMap::new();

        if !req.task_ids.is_empty() || storage_mode == StorageMode::Direct {
            for id in &req.task_ids {
                if conf.checkmode {
                    break;
                }
                perform_task_action(&client, conf, id, &action_payload, &mut tasks_processed).await;
                if conf.sleep > 0 {
                    tokio::time::sleep(Duration::from_millis(conf.sleep)).await;
                }
            }
            return Ok(tonic::Response::new(proto::Dictionary {
                pairs: tasks_processed,
            }));
        }

        match storage_mode {
            StorageMode::File => {
                self.process_file_actions(
                    &client,
                    conf,
                    &path,
                    &action_payload,
                    &mut tasks_processed,
                )
                .await?;
            }
            StorageMode::Database => {
                self.process_db_actions(&client, conf, &action_payload, &mut tasks_processed)
                    .await?;
            }
            StorageMode::Direct => {}
        }

        Ok(tonic::Response::new(proto::Dictionary {
            pairs: tasks_processed,
        }))
    }

    async fn watch_tasks(
        &self,
        request: tonic::Request<proto::WatchTasksRequest>,
    ) -> Result<tonic::Response<Self::WatchTasksStream>, tonic::Status> {
        let req = request.into_inner();
        if req.limit < 0 {
            return Err(CliError::InvalidArgument(format!(
                "limit must be non-negative, got {}",
                req.limit
            ))
            .into());
        }

        let (settings, _) = self.get_state().await;
        let storage_mode = StorageMode::from_request(&req.mode, settings.db)?;
        if storage_mode == StorageMode::Direct {
            return Err(CliError::InvalidArgument(
                "WatchTasks only supports 'file' or 'db' mode".into(),
            )
            .into());
        }
        if storage_mode == StorageMode::Database && self.db.lock().await.is_none() {
            return Err(CliError::FailedPrecondition(
                "Database mode requested, but database is not enabled in settings".into(),
            )
            .into());
        }

        let poll_interval = Duration::from_millis(if req.poll_interval_ms == 0 {
            1000
        } else {
            u64::from(req.poll_interval_ms).max(100)
        });
        let limit = usize::try_from(req.limit).ok().filter(|&n| n > 0);
        let change_rx = self.queue_notify.subscribe();
        let (tx, rx) = mpsc::channel(16);

        tokio::spawn(run_watch_loop(
            self.clone(),
            storage_mode,
            poll_interval,
            limit,
            req.stop_when_empty,
            req.omit_tasks,
            change_rx,
            tx,
        ));

        Ok(tonic::Response::new(ReceiverStream::new(rx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_mode_resolution() {
        assert_eq!(
            StorageMode::from_request("direct", false).unwrap(),
            StorageMode::Direct
        );
        assert_eq!(
            StorageMode::from_request("grpc", true).unwrap(),
            StorageMode::Direct
        );
        assert_eq!(
            StorageMode::from_request("db", false).unwrap(),
            StorageMode::Database
        );
        assert_eq!(
            StorageMode::from_request("surrealdb", false).unwrap(),
            StorageMode::Database
        );
        assert_eq!(
            StorageMode::from_request("csv", true).unwrap(),
            StorageMode::File
        );
        assert_eq!(
            StorageMode::from_request("file", true).unwrap(),
            StorageMode::File
        );
        assert_eq!(
            StorageMode::from_request("", true).unwrap(),
            StorageMode::Database
        );
        assert_eq!(
            StorageMode::from_request("   ", false).unwrap(),
            StorageMode::File
        );
    }

    #[test]
    fn storage_mode_rejects_unknown_value() {
        let err = StorageMode::from_request("bogus", false).unwrap_err();
        assert!(matches!(err, CliError::InvalidArgument(_)));
    }

    #[test]
    fn truncate_preview_handles_multibyte_utf8() {
        let short = "hello 🌍";
        assert_eq!(truncate_preview(short, 500), short);

        // 498 ASCII bytes + 4-byte emoji crosses the 500-byte boundary
        let mut s = "a".repeat(498);
        s.push('🚀');
        s.push_str("tail");
        let preview = truncate_preview(&s, 500);
        assert!(preview.ends_with("..."));
        assert_eq!(preview.len(), 501); // 498 + "..."

        // CJK 3-byte chars crossing byte 500
        let cjk = "漢".repeat(200);
        let cjk_preview = truncate_preview(&cjk, 500);
        assert!(cjk_preview.ends_with("..."));
        assert_eq!(cjk_preview.chars().count(), 169); // 166 chars (498 bytes) + "..."
    }

    #[test]
    fn anyvalue_datetime_conversion() {
        // 2024-01-02T14:51:04Z = 1_704_207_064_000 ms
        let av = AnyValue::Datetime(1_704_207_064_000, TimeUnit::Milliseconds, &None);
        let dt = anyvalue_to_utc_datetime(&av);
        assert_eq!(dt.timestamp(), 1_704_207_064);
        assert_eq!(anyvalue_to_clean_string(&av), "2024-01-02T14:51:04+00:00");

        // Epoch
        let epoch = AnyValue::Datetime(0, TimeUnit::Milliseconds, &None);
        assert_eq!(anyvalue_to_utc_datetime(&epoch).timestamp(), 0);
        assert_eq!(
            anyvalue_to_clean_string(&epoch),
            "1970-01-01T00:00:00+00:00"
        );

        // Negative timestamp (1.5 seconds before epoch)
        let neg = AnyValue::Datetime(-1_500, TimeUnit::Milliseconds, &None);
        let neg_dt = anyvalue_to_utc_datetime(&neg);
        assert_eq!(neg_dt.timestamp_millis(), -1_500);
    }
}
