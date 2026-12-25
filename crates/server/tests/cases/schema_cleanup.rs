//! Test schemas must not pile up in the test database: each one goes with its
//! test, and a later run drops what a killed run left behind.
use super::*;

async fn schema_exists(schema: &str) -> bool {
    let mut conn = connect_to_test_database().await.unwrap();
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname = $1)")
        .bind(schema)
        .fetch_one(&mut conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn schema_goes_with_its_test_also_when_the_test_panics() {
    for panics in [false, true] {
        let (sender, receiver) = std::sync::mpsc::channel();
        // A thread and a runtime of its own, as `#[tokio::test]` gives every test.
        let test = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let (_app, pool) = test_app_with_pool().await;
                    let schema: String = sqlx::query_scalar("SELECT current_schema()")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                    sender.send(schema).unwrap();
                    // The hard case: the test ends with a transaction open, and
                    // the DROP has to wait for the locks that it holds.
                    let mut open = pool.begin().await.unwrap();
                    sqlx::query("UPDATE tenants SET name = 'Changed'")
                        .execute(&mut *open)
                        .await
                        .unwrap();
                    assert!(!panics, "this panic is part of the test");
                });
        });
        assert_eq!(test.join().is_err(), panics);
        let schema = receiver.recv().unwrap();
        assert!(
            !schema_exists(&schema).await,
            "{schema} is still there (panics: {panics})"
        );
    }
}

#[tokio::test]
async fn sweep_drops_only_a_schema_that_no_test_can_be_using() {
    let in_use = TestSchema::create().await;

    // What a killed run leaves: the schema, and no session that holds its lock.
    let mut abandoned = TestSchema::create().await;
    sqlx::raw_sql("SELECT pg_advisory_unlock_all()")
        .execute(&mut abandoned.owner)
        .await
        .unwrap();

    // What a checkout without `TestSchema` makes: no comment, and no lock even
    // while its test is running.
    let mut unmarked = TestSchema::create().await;
    sqlx::raw_sql(&format!(
        "COMMENT ON SCHEMA \"{}\" IS NULL; SELECT pg_advisory_unlock_all()",
        unmarked.name
    ))
    .execute(&mut unmarked.owner)
    .await
    .unwrap();

    let mut conn = connect_to_test_database().await.unwrap();
    sweep_abandoned_schemas(&mut conn).await.unwrap();

    assert!(
        schema_exists(&in_use.name).await,
        "a running test lost its schema"
    );
    assert!(
        schema_exists(&unmarked.name).await,
        "nothing shows that this one is unused"
    );
    // Another run's sweep can be the one that is dropping it, so give it time.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while schema_exists(&abandoned.name).await {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the leftover is still there");
}
