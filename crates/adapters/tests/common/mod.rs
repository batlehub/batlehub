//! Shared by the `pg_*` suites.

/// `DATABASE_URL`, or `None` to skip — unless `BATLEHUB_REQUIRE_DB=1`, which
/// CI sets wherever it provides a database, so a missing URL fails the suite
/// instead of passing it green without having run.
pub fn require_db_url() -> Option<String> {
    let url = std::env::var("DATABASE_URL").ok();
    if url.is_none() && std::env::var("BATLEHUB_REQUIRE_DB").is_ok_and(|v| v == "1") {
        panic!("DATABASE_URL is not set and BATLEHUB_REQUIRE_DB=1: refusing to skip");
    }
    url
}

/// Held around every `CREATE DATABASE` of this test crate: two at once copy
/// `template1` together and Postgres refuses the second (55006).
pub static CREATE_DATABASE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A fresh database next to `DATABASE_URL`'s, and its URL and name: for a test
/// that changes what every connection sees (the audit chain, a renamed table),
/// since all the files of this test crate share one process and one database.
pub async fn fresh_database(prefix: &str) -> Option<(String, String)> {
    let url = require_db_url()?;
    let name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::PgPool::connect(&url)
        .await
        .expect("connect to postgres");
    let _one_at_a_time = CREATE_DATABASE.lock().await;
    // `name` is a UUID this test generated: nothing outside it reaches the SQL.
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .expect("create a database for the test");
    let base = url.rsplit_once('/').map_or(url.as_str(), |(b, _)| b);
    Some((format!("{base}/{name}"), name))
}

/// Drops a database [`fresh_database`] made; best effort, as cleanup.
pub async fn drop_database(name: &str) {
    if let Some(url) = require_db_url() {
        if let Ok(admin) = sqlx::PgPool::connect(&url).await {
            let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE {name} WITH (FORCE)"
            )))
            .execute(&admin)
            .await;
        }
    }
}
