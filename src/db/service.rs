use serde::Deserialize;
use surrealdb::Surreal;
use surrealdb::engine::remote::ws::{Client, Ws, Wss};
use surrealdb::opt::auth::Root;
use surrealdb_types::{RecordId, SurrealValue};

use crate::config::Database;
use crate::db::types::Task;
use crate::error::CliError;

#[derive(Debug)]
pub struct DBService {
    conf: Database,
    db: Surreal<Client>,
}

#[derive(Debug, Deserialize, SurrealValue)]
struct CountRow {
    count: i64,
}

async fn connect_surreal(db_conf: &Database) -> surrealdb::Result<Surreal<Client>> {
    let url = db_conf.url.trim();
    let client = if let Some(stripped) = url.strip_prefix("ws://") {
        Surreal::new::<Ws>(stripped).await?
    } else if let Some(stripped) = url.strip_prefix("wss://") {
        Surreal::new::<Wss>(stripped).await?
    } else if url.starts_with("127.0.0.1")
        || url.starts_with("localhost")
        || url.starts_with("0.0.0.0")
    {
        Surreal::new::<Ws>(url).await?
    } else {
        Surreal::new::<Wss>(url).await?
    };

    client
        .use_ns(&db_conf.namespace)
        .use_db(&db_conf.name)
        .await?;

    client
        .signin(Root {
            username: db_conf.user.clone(),
            password: db_conf.password.clone(),
        })
        .await?;

    Ok(client)
}

impl DBService {
    /// Connects to `SurrealDB` using the provided configuration.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Database`] if connecting, selecting namespace/database, or authenticating fails.
    pub async fn new(db_conf: Database) -> Result<Self, CliError> {
        let client = connect_surreal(&db_conf).await?;
        Ok(Self {
            conf: db_conf,
            db: client,
        })
    }

    /// Reconnects to `SurrealDB` using `new_conf` and replaces the active client and configuration.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Database`] if connecting or authenticating with `new_conf` fails.
    pub async fn db_reload(&mut self, new_conf: Database) -> Result<(), CliError> {
        let client = connect_surreal(&new_conf).await?;
        self.db = client;
        self.conf = new_conf;
        tracing::info!("Database reloaded successfully (url={})", self.conf.url);
        Ok(())
    }

    /// Inserts a task record into the `task` table.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Database`] if the query fails.
    pub async fn db_create_entry(&self, task: Task) -> Result<Option<Task>, CliError> {
        let mut response = self
            .db
            .query(
                "
                CREATE task SET
                    process_instance_task_information_creation_date = <datetime>$creation_date,
                    objects_name = $objects_name,
                    process_instance_task_details_key = $task_key,
                    process_definition_tasks_task_name = $task_name,
                    process_instance_task_information_target_user = $target_user
                ",
            )
            .bind((
                "creation_date",
                task.process_instance_task_information_creation_date
                    .to_rfc3339(),
            ))
            .bind(("objects_name", task.objects_name))
            .bind(("task_key", task.process_instance_task_details_key))
            .bind(("task_name", task.process_definition_tasks_task_name))
            .bind((
                "target_user",
                task.process_instance_task_information_target_user,
            ))
            .await?;

        let created: Option<Task> = response.take(0)?;
        Ok(created)
    }

    /// Deletes all task records from the given table.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Database`] if the delete operation fails.
    pub async fn db_delete_all(&self, table: &str) -> Result<Vec<Task>, CliError> {
        let deleted: Vec<Task> = self.db.delete(table).await?;
        Ok(deleted)
    }

    /// Deletes a single record by its `SurrealDB` [`RecordId`].
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Database`] if the query fails.
    pub async fn db_delete_by_id(&self, record: RecordId) -> Result<(), CliError> {
        self.db.query("DELETE $id").bind(("id", record)).await?;
        Ok(())
    }

    /// Counts tasks server-side without transferring full records.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Database`] if the query or deserialization fails.
    pub async fn db_count_tasks(&self) -> Result<i32, CliError> {
        let mut response = self.db.query("SELECT count() FROM task GROUP ALL").await?;
        let rows: Vec<CountRow> = response.take(0)?;
        let count = rows.first().map_or(0, |row| row.count);
        Ok(i32::try_from(count).unwrap_or(i32::MAX))
    }

    /// Fetches the oldest task ordered by creation date ascending.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::EntityNotFound`] if the `task` table is empty,
    /// or [`CliError::Database`] if the query fails.
    pub async fn db_get_first_row(&self) -> Result<Task, CliError> {
        let mut result: Vec<Task> = self
            .db
            .query("SELECT * FROM task ORDER BY process_instance_task_information_creation_date ASC LIMIT 1;")
            .await?
            .take(0)?;

        result.pop().ok_or(CliError::EntityNotFound {
            entity: "Task",
            id: 0,
        })
    }

    /// Lists queued tasks from `SurrealDB` ordered oldest-first, optionally capped at `limit`.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Database`] if the query or deserialization fails.
    pub async fn db_list_tasks(&self, limit: Option<i32>) -> Result<Vec<Task>, CliError> {
        let mut response = if let Some(max) = limit.filter(|&n| n > 0) {
            self.db
                .query("SELECT * FROM task ORDER BY process_instance_task_information_creation_date ASC LIMIT $limit;")
                .bind(("limit", max))
                .await?
        } else {
            self.db
                .query("SELECT * FROM task ORDER BY process_instance_task_information_creation_date ASC;")
                .await?
        };
        let tasks: Vec<Task> = response.take(0)?;
        Ok(tasks)
    }
}
