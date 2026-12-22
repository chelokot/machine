use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};

pub fn read(home: &Path) -> Result<HashMap<String, String>> {
    let database = home.join(".t3/userdata/statev2.sqlite");
    if !database.exists() {
        return Ok(HashMap::new());
    }
    let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    let mut statement = connection.prepare(
        "SELECT thread_id, title, json_extract(payload_json, '$.worktreePath')
         FROM orchestration_v2_projection_threads ORDER BY created_at DESC",
    )?;
    let mut titles = HashMap::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let title: String = row.get(1)?;
        if let Some(name) = row.get::<_, Option<String>>(2)?.as_deref().and_then(|path| path.rsplit('/').next()) {
            titles.insert(name.to_owned(), title.clone());
        }
        titles.insert(row.get(0)?, title);
    }
    Ok(titles)
}
