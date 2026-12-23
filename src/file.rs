use std::{
    fs::{self, File, OpenOptions},
    path::Path,
};

use polars::{
    datatypes::AnyValue,
    frame::DataFrame,
    io::{SerReader, SerWriter},
    lazy::frame::IntoLazy,
    prelude::{CsvReader, CsvWriter},
};

use crate::{
    datapolars::{
        COL_CREATION_DATE, COL_OBJECT_NAME, COL_TARGET_USER, COL_TASK_KEY, COL_TASK_NAME,
    },
    error::CliError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvTaskRecord {
    pub creation_date: String,
    pub object_name: String,
    pub key: String,
    pub task_name: String,
    pub target_user: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvSnapshot {
    pub total_count: usize,
    pub tasks: Vec<CsvTaskRecord>,
}

fn anyvalue_to_csv_string(val: &AnyValue<'_>) -> String {
    match val {
        AnyValue::Null => String::new(),
        AnyValue::String(s) => (*s).to_string(),
        AnyValue::StringOwned(s) => s.to_string(),
        other => other.to_string().trim_matches('"').to_string(),
    }
}

/// Loads a snapshot of queued tasks from the CSV file at `path`.
///
/// # Errors
///
/// Returns [`CliError::Polars`] if the CSV cannot be parsed or is missing expected columns.
pub fn load_csv_snapshot(
    path: &str,
    limit: Option<usize>,
    omit_tasks: bool,
) -> Result<CsvSnapshot, CliError> {
    if !Path::new(path).exists() || fs::metadata(path).map_or(0, |m| m.len()) == 0 {
        return Ok(CsvSnapshot {
            total_count: 0,
            tasks: Vec::new(),
        });
    }

    let df = CsvReader::from_path(path)?.finish()?;
    let total_count = df.height();
    if omit_tasks || total_count == 0 {
        return Ok(CsvSnapshot {
            total_count,
            tasks: Vec::new(),
        });
    }

    let creation_dates = df.column(COL_CREATION_DATE)?;
    let object_names = df.column(COL_OBJECT_NAME)?;
    let task_keys = df.column(COL_TASK_KEY)?;
    let task_names = df.column(COL_TASK_NAME)?;
    let target_users = df.column(COL_TARGET_USER)?;

    let take = limit.unwrap_or(total_count).min(total_count);
    let mut tasks = Vec::with_capacity(take);
    for idx in 0..take {
        tasks.push(CsvTaskRecord {
            creation_date: anyvalue_to_csv_string(&creation_dates.get(idx)?),
            object_name: anyvalue_to_csv_string(&object_names.get(idx)?),
            key: anyvalue_to_csv_string(&task_keys.get(idx)?),
            task_name: anyvalue_to_csv_string(&task_names.get(idx)?),
            target_user: anyvalue_to_csv_string(&target_users.get(idx)?),
        });
    }

    Ok(CsvSnapshot { total_count, tasks })
}

/// Writes `out` to `file`, including the CSV header only when the file is currently empty.
///
/// # Errors
///
/// Returns [`CliError::Polars`] if serializing the `DataFrame` to CSV fails.
pub fn file_header(mut file: File, mut out: DataFrame) -> Result<DataFrame, CliError> {
    if out.height() == 0 {
        return Ok(out);
    }
    let include_header = file.metadata().map_or(true, |m| m.len() == 0);
    CsvWriter::new(&mut file)
        .include_header(include_header)
        .finish(&mut out)?;
    Ok(out)
}

/// Appends a `DataFrame` to the CSV file at `path`, writing the header only if the file is new or empty.
///
/// # Errors
///
/// Returns [`CliError::Io`] if opening the file fails or [`CliError::Polars`] if writing CSV fails.
pub fn append_tasks_to_csv(path: &str, out: DataFrame) -> Result<(), CliError> {
    if out.height() == 0 {
        return Ok(());
    }
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    file_header(file, out)?;
    Ok(())
}

/// Reads all task keys (`Process Instance.Task Details.Key`) from the CSV file at `path`.
///
/// # Errors
///
/// Returns [`CliError::Polars`] if the CSV cannot be parsed or lacks the task key column.
pub fn load_task_keys(path: &str) -> Result<Vec<String>, CliError> {
    if !Path::new(path).exists() || fs::metadata(path).map_or(0, |m| m.len()) == 0 {
        return Ok(Vec::new());
    }

    let df = CsvReader::from_path(path)?.finish()?;
    if df.height() == 0 {
        return Ok(Vec::new());
    }

    let col = df.column(COL_TASK_KEY)?;
    let keys: Vec<String> = col
        .iter()
        .map(|av| av.to_string().trim_matches('"').to_string())
        .filter(|s| !s.is_empty() && s != "null")
        .collect();

    Ok(keys)
}

/// Atomically removes the first row from the CSV file at `path` after a task has been processed.
///
/// # Errors
///
/// Returns [`CliError::Io`] on filesystem errors, [`CliError::Polars`] on CSV read/write errors,
/// or [`CliError::Internal`] if the row count exceeds `u32::MAX`.
pub fn pop_first_csv_row(path: &str) -> Result<(), CliError> {
    if !Path::new(path).exists() || fs::metadata(path).map_or(0, |m| m.len()) == 0 {
        return Ok(());
    }

    let df = CsvReader::from_path(path)?.finish()?;
    let length = df.height();

    let mut updated_df = if length <= 1 {
        df.clear()
    } else {
        let remaining = u32::try_from(length - 1)
            .map_err(|_| CliError::Internal(format!("CSV row count exceeds u32::MAX: {length}")))?;
        df.lazy().slice(1, remaining).collect()?
    };

    let tmp_path = format!("{path}.tmp");
    let write_result = (|| -> Result<(), CliError> {
        let mut file = File::create(&tmp_path)?;
        CsvWriter::new(&mut file)
            .include_header(true)
            .finish(&mut updated_df)?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }

    write_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datapolars::{
        COL_CREATION_DATE, COL_OBJECT_NAME, COL_TARGET_USER, COL_TASK_KEY, COL_TASK_NAME,
    };
    use assert_fs::NamedTempFile;
    use polars::prelude::{NamedFrom, Series};

    #[test]
    fn csv_append_load_and_pop_lifecycle() {
        let temp = NamedTempFile::new("tasks_test.csv").unwrap();
        let path = temp.path().to_str().unwrap();

        let df = DataFrame::new(vec![
            Series::new(
                COL_CREATION_DATE,
                vec!["2024-01-02T14:51:04.000", "2024-01-03T14:51:04.000"],
            ),
            Series::new(COL_OBJECT_NAME, vec!["AAccount", "AAccount"]),
            Series::new(COL_TASK_KEY, vec![622_483_i64, 622_484_i64]),
            Series::new(COL_TASK_NAME, vec!["Update Number", "Update Number"]),
            Series::new(COL_TARGET_USER, vec!["ttuserid", "aauserid"]),
        ])
        .unwrap();

        append_tasks_to_csv(path, df).unwrap();

        let keys = load_task_keys(path).unwrap();
        assert_eq!(keys, vec!["622483".to_string(), "622484".to_string()]);

        pop_first_csv_row(path).unwrap();
        let keys_after_first_pop = load_task_keys(path).unwrap();
        assert_eq!(keys_after_first_pop, vec!["622484".to_string()]);

        pop_first_csv_row(path).unwrap();
        let keys_after_second_pop = load_task_keys(path).unwrap();
        assert_eq!(keys_after_second_pop, Vec::<String>::new());

        assert!(!Path::new(&format!("{path}.tmp")).exists());
    }

    #[test]
    fn missing_and_empty_csv_return_empty_keys_and_noop_pop() {
        let missing = "/tmp/requestsautomation_definitely_missing_12345.csv";
        assert_eq!(load_task_keys(missing).unwrap(), Vec::<String>::new());
        assert!(pop_first_csv_row(missing).is_ok());

        let temp = NamedTempFile::new("empty_tasks.csv").unwrap();
        let path = temp.path().to_str().unwrap();
        assert_eq!(load_task_keys(path).unwrap(), Vec::<String>::new());
        assert!(pop_first_csv_row(path).is_ok());
    }

    #[test]
    fn csv_missing_task_key_column_returns_error() {
        let temp = NamedTempFile::new("missing_col.csv").unwrap();
        let path = temp.path().to_str().unwrap();
        fs::write(path, "OtherCol\nvalue1\n").unwrap();

        let err = load_task_keys(path).unwrap_err();
        assert!(matches!(err, CliError::Polars(_)));
    }

    #[test]
    fn load_csv_snapshot_handles_missing_empty_limit_and_omit_tasks() {
        let missing = "/tmp/requestsautomation_missing_snapshot_12345.csv";
        let missing_snap = load_csv_snapshot(missing, None, false).unwrap();
        assert_eq!(missing_snap.total_count, 0);
        assert_eq!(missing_snap.tasks, Vec::new());

        let temp = NamedTempFile::new("snapshot_tasks.csv").unwrap();
        let path = temp.path().to_str().unwrap();
        let empty_snap = load_csv_snapshot(path, None, false).unwrap();
        assert_eq!(empty_snap.total_count, 0);
        assert_eq!(empty_snap.tasks, Vec::new());

        let df = DataFrame::new(vec![
            Series::new(
                COL_CREATION_DATE,
                vec!["2024-01-02T14:51:04.000", "2024-01-03T14:51:04.000"],
            ),
            Series::new(COL_OBJECT_NAME, vec!["AD User", "OID User"]),
            Series::new(COL_TASK_KEY, vec![622_483_i64, 622_484_i64]),
            Series::new(COL_TASK_NAME, vec!["Create User", "Update User"]),
            Series::new(COL_TARGET_USER, vec!["u1", "u2"]),
        ])
        .unwrap();
        append_tasks_to_csv(path, df).unwrap();

        let full = load_csv_snapshot(path, None, false).unwrap();
        assert_eq!(full.total_count, 2);
        assert_eq!(full.tasks.len(), 2);
        assert_eq!(full.tasks[0].key, "622483");
        assert_eq!(full.tasks[1].object_name, "OID User");

        let limited = load_csv_snapshot(path, Some(1), false).unwrap();
        assert_eq!(limited.total_count, 2);
        assert_eq!(limited.tasks.len(), 1);
        assert_eq!(limited.tasks[0].key, "622483");

        let omitted = load_csv_snapshot(path, None, true).unwrap();
        assert_eq!(omitted.total_count, 2);
        assert_eq!(omitted.tasks, Vec::new());
    }
}
