//! Storage contract for native graphs produced by snapshot linking.
use anyhow::{bail, Result};
use rusqlite::Connection;

pub const NATIVE_LINK_STAGE: &str = "merge";
pub const CALL_EDGE_IDENTITY_VERSION: u64 = 2;

pub const NATIVE_LINK_TABLES: &str = "
CREATE TABLE merge_target_identities (
    target_id INTEGER PRIMARY KEY REFERENCES link_targets(id),
    identity BLOB NOT NULL CHECK(length(identity) = 32)
);
CREATE TABLE merge_function_identities (
    function_id INTEGER PRIMARY KEY REFERENCES functions(id),
    identity BLOB NOT NULL CHECK(length(identity) = 32)
);
CREATE TABLE merge_call_site_identities (
    call_site_id INTEGER PRIMARY KEY REFERENCES call_sites_data(id),
    identity BLOB NOT NULL CHECK(length(identity) = 32)
);";

/// Older linked graphs are still readable for graph queries. Mixing identity
/// generations during linking would split overlapping nodes and edges.
pub fn is_native_link_run(options: &serde_json::Value) -> bool {
    matches!(
        options["stage"].as_str(),
        Some(NATIVE_LINK_STAGE | "native_link")
    )
}

/// Validate provenance before choosing between derived and inherited IDs.
pub fn has_link_identities(conn: &Connection) -> Result<bool> {
    let options = crate::inspect::run_options(conn)?.unwrap_or_default();
    let tables = [
        crate::table_exists(conn, "merge_target_identities")?,
        crate::table_exists(conn, "merge_function_identities")?,
        crate::table_exists(conn, "merge_call_site_identities")?,
    ];
    if !is_native_link_run(&options)
        && options.get("call_edge_identity_version").is_none()
        && !tables.contains(&true)
    {
        return Ok(false);
    }
    if options["stage"] != NATIVE_LINK_STAGE
        || options["call_edge_identity_version"] != CALL_EDGE_IDENTITY_VERSION
        || tables.contains(&false)
    {
        bail!("unsupported or incomplete native link identities; run trace merge on the original analysis snapshots");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_link_queries_recognize_preview_but_staging_requires_current_identities() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE analysis_run (id INTEGER PRIMARY KEY, options_json TEXT); INSERT INTO analysis_run VALUES (1, '{}');").unwrap();
        assert!(!has_link_identities(&conn).unwrap());
        let set_options = |options: serde_json::Value| {
            conn.execute(
                "UPDATE analysis_run SET options_json = ?1",
                [options.to_string()],
            )
            .unwrap();
        };
        let preview = json!({"stage": "native_link", "call_edge_identity_version": CALL_EDGE_IDENTITY_VERSION});
        assert!(is_native_link_run(&preview));
        set_options(preview);
        conn.execute_batch(NATIVE_LINK_TABLES).unwrap();
        assert!(has_link_identities(&conn).is_err());
        set_options(json!({"stage": NATIVE_LINK_STAGE, "call_edge_identity_version": 1}));
        assert!(has_link_identities(&conn).is_err());
        set_options(
            json!({"stage": NATIVE_LINK_STAGE, "call_edge_identity_version": CALL_EDGE_IDENTITY_VERSION}),
        );
        assert!(has_link_identities(&conn).unwrap());
        conn.execute_batch("DROP TABLE merge_call_site_identities")
            .unwrap();
        assert!(has_link_identities(&conn).is_err());
    }
}
