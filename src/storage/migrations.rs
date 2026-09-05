use turso::Connection;

struct Migration {
    version: i64,
    sql: &'static str,
}

// ?????
const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    sql: include_str!("../../migrations/0001_jobs.sql"),
}];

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

        let sql = format!(
            r#"
            BEGIN IMMEDIATE;

            {}

            INSERT INTO schema_migrations (version)
            VALUES({});

            COMMIT;
            "#,
            migration.sql, migration.version,
        );

        connection.execute_batch(sql).await?;
    }

    Ok(())
}
