//! Batch reverse dependency queries for the affected command.
use std::collections::{BTreeSet, HashSet};

use rusqlite::Connection;

pub(crate) fn affected_files_for_changes(
    conn: &Connection,
    changed_files: &[String],
    depth: usize,
) -> Result<Vec<String>, String> {
    let mut paths = BTreeSet::new();
    let mut seen = HashSet::new();
    // Only use a suffix when there is no exact project-relative path.
    // Keep the common exact path on the file_path index. A UNION forces
    // SQLite to scan nodes even when the fallback has no rows to return.
    let mut exact = conn
        .prepare("SELECT id, file_path FROM nodes WHERE file_path = ?1")
        .map_err(|err| err.to_string())?;
    // Slash boundaries keep auth.ts distinct from oauth.ts and substr
    // treats underscores and percent signs in filenames literally.
    let mut suffix = conn
        .prepare(
            "SELECT id, file_path FROM nodes WHERE substr(file_path, -length(?1)-1) = '/' || ?1",
        )
        .map_err(|err| err.to_string())?;
    for path in changed_files {
        let mut found = false;
        for stmt in [&mut exact, &mut suffix] {
            let mut rows = stmt.query([path]).map_err(|err| err.to_string())?;
            while let Some(row) = rows.next().map_err(|err| err.to_string())? {
                seen.insert(row.get::<_, String>(0).map_err(|err| err.to_string())?);
                paths.insert(row.get::<_, String>(1).map_err(|err| err.to_string())?);
                found = true;
            }
            if found {
                break;
            }
        }
        if !found {
            paths.insert(path.clone());
        }
    }
    let mut frontier = seen.iter().cloned().collect::<Vec<_>>();
    let mut dependents = conn
        .prepare(
            "SELECT DISTINCT n.id, n.file_path FROM edges e JOIN nodes n ON n.id = e.source
         WHERE e.target IN (SELECT value FROM json_each(?))
           AND e.kind IN ('calls','imports','instantiates','references')",
        )
        .map_err(|err| err.to_string())?;
    for _ in 0..depth {
        if frontier.is_empty() {
            break;
        }
        let ids = serde_json::to_string(&frontier).map_err(|err| err.to_string())?;
        let mut rows = dependents.query([ids]).map_err(|err| err.to_string())?;
        frontier.clear();
        while let Some(row) = rows.next().map_err(|err| err.to_string())? {
            let id = row.get::<_, String>(0).map_err(|err| err.to_string())?;
            if seen.insert(id.clone()) {
                paths.insert(row.get::<_, String>(1).map_err(|err| err.to_string())?);
                frontier.push(id);
            }
        }
    }
    Ok(paths.into_iter().collect())
}
