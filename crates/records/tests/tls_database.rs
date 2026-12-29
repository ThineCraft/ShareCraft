//! The database connection can use TLS, which managed PostgreSQL services require.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use records::Db;

/// A stand-in that answers PostgreSQL's request for TLS with `N`, "no". A client built without
/// TLS gives up before it asks; one built with TLS asks and reports the refusal.
#[tokio::test]
async fn require_tls_reaches_the_tls_layer() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = [0u8; 8];
            if stream.read_exact(&mut request).is_ok() {
                let _ = stream.write_all(b"N");
                // Held open until the client hangs up.
                let _ = stream.read(&mut request);
            }
        }
    });

    let url = format!("postgres://x:y@127.0.0.1:{port}/z?sslmode=require");
    let error = Db::connect(&url)
        .await
        .expect_err("the stand-in refuses TLS")
        .to_string();
    assert!(error.contains("server does not support TLS"), "{error}");
}

/// Against a real server with TLS on; CI starts one (check.yml).
#[tokio::test]
async fn tls_database_connects() {
    let Ok(url) = std::env::var("TEST_TLS_DATABASE_URL") else {
        println!("skipped: TEST_TLS_DATABASE_URL is not set");
        return;
    };
    let db = Db::connect(&url).await.unwrap();
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(db.test_pool())
        .await
        .unwrap();
    assert_eq!(one, 1);
    let ssl: bool = sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
        .fetch_one(db.test_pool())
        .await
        .unwrap();
    assert!(ssl, "the connection is not encrypted");
}
