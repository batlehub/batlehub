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
