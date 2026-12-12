use turso::Connection;

struct Migration {
    version: i64,
    sql: &'static str,
}

/// Applied in order; each runs once, inside its own transaction.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: include_str!("../../migrations/0001_jobs.sql"),
    },
    Migration {
        version: 2,
        sql: include_str!("../../migrations/0002_host_state.sql"),
    },
    Migration {
        version: 3,
        sql: include_str!("../../migrations/0003_release_notes.sql"),
    },
];

pub async fn run(connection: &Connection) -> turso::Result<()> {
    connection
        .execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS schema_migrations (
                version     INTEGER PRIMARY KEY,
                applied_at  INTEGER NOT NULL DEFAULT (unixepoch())
            );
            "#,
        )
        .await?;

    for migration in MIGRATIONS {
        let mut rows = connection
            .query(
                "SELECT version FROM schema_migrations WHERE version = ?1",
                [migration.version],
            )
            .await?;

        if rows.next().await?.is_some() {
            continue;
        }
        drop(rows);

        let sql = format!(
            "BEGIN IMMEDIATE;\n{}\nINSERT INTO schema_migrations (version) VALUES ({});\nCOMMIT;",
            migration.sql, migration.version,
        );

        if let Err(error) = connection.execute_batch(sql).await {
            let _ = connection.execute_batch("ROLLBACK;").await;
            return Err(error);
        }
    }

    Ok(())
}
