//! Real HTTP and durable-store acceptance without provider credentials.
use super::{
    http::Service,
    store::{Store, Upload},
};
use crate::config::files::FilesConfig;
use anyhow::{Context, Result, ensure};
use axum::Router;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use serde_json::Value;

async fn database(url: &str) -> Result<DatabaseConnection> {
    let db = crate::db::connect(url).await?;
    crate::db::run_migrations(&db).await?;
    Ok(db)
}

fn upload<'a>(data: &'a [u8], key: Option<&'a str>) -> Upload<'a> {
    Upload {
        filename: "report.txt",
        mime: "text/plain",
        data,
        expires: None,
        key,
    }
}

#[tokio::test]
async fn originals_survive_restart_and_deleted_upload_keys_do_not_revive_files() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let url = format!("sqlite://{}", directory.path().join("files.db").display());
    let db = database(&url).await?;
    let store = Store::new(db.clone(), FilesConfig::default());
    let data = vec![b'A'; 600_000];
    let first = store.upload("local", upload(&data, Some("key"))).await?;
    ensure!(store.upload("local", upload(&data, Some("key"))).await?.id == first.id);
    ensure!(store.upload("other", upload(&data, Some("key"))).await?.id != first.id);
    ensure!(store.metadata("other", &first.id).await.is_err());
    ensure!(
        store
            .upload("local", upload(b"changed", Some("key")))
            .await
            .err()
            .context("expected conflict")?
            .status
            == http::StatusCode::CONFLICT
    );
    drop(store);
    db.close().await?;
    let db = database(&url).await?;
    let store = Store::new(db.clone(), FilesConfig::default());
    ensure!(store.content("local", &first.id).await?.1 == data);
    store.delete("local", &first.id).await?;
    ensure!(store.content("local", &first.id).await.is_err());
    ensure!(
        store
            .upload("local", upload(&data, Some("key")))
            .await
            .err()
            .context("expected gone")?
            .status
            == http::StatusCode::GONE
    );
    ensure!(
        store
            .upload("local", upload(&data, Some("another key")))
            .await?
            .id
            != first.id
    );
    db.close().await?;
    Ok(())
}

async fn quota_and_lifecycle(db: DatabaseConnection) -> Result<()> {
    let config = FilesConfig {
        max_file_bytes: 16,
        owner_bytes: 16,
        instance_bytes: 32,
        owner_files: 2,
        instance_files: 4,
        ..Default::default()
    };
    let store = Store::new(db.clone(), config);
    let first = store
        .upload("owner", upload(b"1234567890123456", Some("key")))
        .await?;
    // A full quota must still allow an equivalent upload replay.
    ensure!(
        store
            .upload("owner", upload(b"1234567890123456", Some("key")))
            .await?
            .id
            == first.id
    );
    ensure!(
        store
            .upload("owner", upload(b"x", None))
            .await
            .err()
            .context("quota")?
            .status
            == http::StatusCode::TOO_MANY_REQUESTS
    );
    store.delete("owner", &first.id).await?;
    let second = store.upload("owner", upload(b"small", None)).await?;
    let backend = db.get_database_backend();
    use sea_orm::sea_query::{Alias, Expr, Query};
    let q = Query::update()
        .table(Alias::new("managed_files"))
        .value(Alias::new("expires_at"), chrono::Utc::now().timestamp() - 1)
        .and_where(Expr::col(Alias::new("id")).eq(&second.id))
        .to_owned();
    db.execute(backend.build(&q)).await?;
    ensure!(store.metadata("owner", &second.id).await.is_err());
    store.maintain().await?;
    let row = db
        .query_one(Statement::from_string(
            backend,
            "SELECT bytes,files FROM managed_file_usage WHERE scope='owner:owner'",
        ))
        .await?
        .context("owner usage")?;
    ensure!(row.try_get::<i64>("", "bytes")? == 0);
    ensure!(row.try_get::<i64>("", "files")? == 2);
    let q = Query::update()
        .table(Alias::new("managed_files"))
        .value(
            Alias::new("deleted_at"),
            chrono::Utc::now().timestamp() - 86401,
        )
        .to_owned();
    db.execute(backend.build(&q)).await?;
    store.maintain().await?;
    ensure!(store.list("owner", None, true, 100).await?.is_empty());
    let row = db
        .query_one(Statement::from_string(
            backend,
            "SELECT bytes,files FROM managed_file_usage WHERE scope='owner:owner'",
        ))
        .await?
        .context("owner usage")?;
    ensure!(row.try_get::<i64>("", "bytes")? == 0 && row.try_get::<i64>("", "files")? == 0);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn sqlite_quota_replay_expiry_and_reclamation() -> Result<()> {
    quota_and_lifecycle(database("sqlite::memory:").await?).await
}

#[cfg(feature = "db-postgres")]
#[tokio::test]
async fn postgres_quota_replay_expiry_and_reclamation() -> Result<()> {
    let Ok(url) = std::env::var("BITROUTER_FILES_TEST_POSTGRES_URL") else {
        return Ok(());
    };
    quota_and_lifecycle(database(&url).await?).await
}

fn multipart(filename: &str, data: &[u8], purpose: bool) -> Vec<u8> {
    let mut body = Vec::new();
    if purpose {
        body.extend_from_slice(b"--files-boundary\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nuser_data\r\n");
    }
    body.extend_from_slice(format!("--files-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: text/plain\r\n\r\n").as_bytes());
    body.extend_from_slice(data);
    body.extend_from_slice(b"\r\n--files-boundary--\r\n");
    body
}

struct Server {
    url: String,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn server(db: DatabaseConnection, local: bool) -> Result<Server> {
    let service = Service::new(db, FilesConfig::default(), local)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let router = service.mount(Router::new());
    Ok(Server {
        url,
        task: tokio::spawn(async move { axum::serve(listener, router).await }),
    })
}

#[tokio::test]
async fn http_upload_dialects_pagination_download_delete_and_partial_upload() -> Result<()> {
    let db = database("sqlite::memory:").await?;
    let server = server(db.clone(), true).await?;
    let client = reqwest::Client::new();
    let path = format!("{}/v1/files", server.url);
    let body = multipart("report.txt", b"report body", true);
    let first: Value = client
        .post(&path)
        .header(
            "content-type",
            "multipart/form-data; boundary=files-boundary",
        )
        .header("idempotency-key", "same-upload")
        .body(body.clone())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(first["object"] == "file" && first["purpose"] == "user_data");
    let id = first["id"].as_str().context("file ID")?;
    let replay: Value = client
        .post(&path)
        .header(
            "content-type",
            "multipart/form-data; boundary=files-boundary",
        )
        .header("idempotency-key", "same-upload")
        .body(body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(first == replay);
    let second: Value = client
        .post(&path)
        .header("anthropic-version", "2026-10-21")
        .header(
            "content-type",
            "multipart/form-data; boundary=files-boundary",
        )
        .body(multipart("second.txt", b"another body", false))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        second["type"] == "file"
            && second["downloadable"] == true
            && second.get("object").is_none()
    );
    let page: Value = client
        .get(format!("{path}?limit=1"))
        .header("anthropic-version", "2026-10-21")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let cursor = page["next_page"].as_str().context("next page")?;
    let last: Value = client
        .get(&path)
        .query(&[("limit", "1"), ("page", cursor)])
        .header("anthropic-version", "2026-10-21")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(last["next_page"].is_null() && last["data"][0]["id"] != page["data"][0]["id"]);
    ensure!(
        client
            .get(format!("{path}/{id}/content"))
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?
            .as_ref()
            == b"report body"
    );
    // A disconnected, incomplete multipart request can never publish a file.
    use tokio::io::AsyncWriteExt;
    let mut socket =
        tokio::net::TcpStream::connect(server.url.trim_start_matches("http://")).await?;
    socket.write_all(b"POST /v1/files HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data; boundary=files-boundary\r\nContent-Length: 900\r\n\r\n--files-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"partial.txt\"\r\n\r\npartial").await?;
    socket.shutdown().await?;
    drop(socket);
    let list: Value = client
        .get(&path)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(list["data"].as_array().context("files")?.len() == 2);
    ensure!(
        client.delete(format!("{path}/{id}")).send().await?.status() == reqwest::StatusCode::OK
    );
    ensure!(
        client.get(format!("{path}/{id}")).send().await?.status() == reqwest::StatusCode::NOT_FOUND
    );
    ensure!(
        client
            .post(&path)
            .header("anthropic-version", "unknown")
            .body("ignored")
            .send()
            .await?
            .status()
            == reqwest::StatusCode::BAD_REQUEST
    );
    Ok(())
}

async fn key(db: &DatabaseConnection, user: &str, id: &str) -> Result<String> {
    crate::auth::db::upsert_user(db, user).await?;
    let key = crate::auth::keys::generate();
    crate::auth::db::insert_api_key(
        db,
        &crate::auth::db::NewApiKey {
            id: id.into(),
            key_hash: key.hash,
            user_id: user.into(),
            spend_limit_micro_usd: None,
            rpm_limit: None,
            policy_id: None,
        },
    )
    .await?;
    Ok(key.secret)
}

#[tokio::test]
async fn http_owner_isolation_shared_user_key_rotation_and_revocation() -> Result<()> {
    let db = database("sqlite::memory:").await?;
    let alice = key(&db, "alice", "alice-1").await?;
    let alice2 = key(&db, "alice", "alice-2").await?;
    let bob = key(&db, "bob", "bob-1").await?;
    let server = server(db.clone(), false).await?;
    let client = reqwest::Client::new();
    let path = format!("{}/v1/files", server.url);
    ensure!(client.get(&path).send().await?.status() == reqwest::StatusCode::UNAUTHORIZED);
    let file: Value = client
        .post(&path)
        .bearer_auth(&alice)
        .header(
            "content-type",
            "multipart/form-data; boundary=files-boundary",
        )
        .body(multipart("private.txt", b"private", true))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let id = file["id"].as_str().context("file ID")?;
    ensure!(
        client
            .get(format!("{path}/{id}"))
            .bearer_auth(&bob)
            .send()
            .await?
            .status()
            == reqwest::StatusCode::NOT_FOUND
    );
    ensure!(
        client
            .get(format!("{path}/{id}"))
            .bearer_auth(&alice2)
            .send()
            .await?
            .status()
            == reqwest::StatusCode::OK
    );
    db.execute(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE api_keys SET active=0 WHERE id='alice-2'",
    ))
    .await?;
    ensure!(
        client
            .get(format!("{path}/{id}"))
            .bearer_auth(&alice2)
            .send()
            .await?
            .status()
            == reqwest::StatusCode::UNAUTHORIZED
    );
    let list: Value = client
        .get(&path)
        .bearer_auth(&bob)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(list["data"].as_array().context("list")?.is_empty());
    Ok(())
}

#[tokio::test]
async fn rust_sdk_upload_replay_list_download_and_delete() -> Result<()> {
    let server = server(database("sqlite::memory:").await?, true).await?;
    let sdk = bitrouter_sdk::gateway::GatewayClient::new(&server.url, None)?;
    let options = bitrouter_sdk::gateway::files::UploadOptions {
        idempotency_key: Some("rust-sdk".into()),
        ..Default::default()
    };
    let file = sdk
        .upload_file("rust.txt", "text/plain", b"original".to_vec(), &options)
        .await?;
    ensure!(
        sdk.upload_file("rust.txt", "text/plain", b"original".to_vec(), &options)
            .await?
            .id
            == file.id
    );
    ensure!(sdk.file(&file.id).await? == file);
    ensure!(sdk.file_content(&file.id).await? == b"original");
    let page = sdk.files(None, 1).await?;
    ensure!(page.data.as_slice() == std::slice::from_ref(&file));
    ensure!(sdk.delete_file(&file.id).await?.deleted);
    ensure!(sdk.file(&file.id).await.is_err());
    Ok(())
}

#[tokio::test]
async fn previous_store_upgrades_atomically_without_losing_existing_users() -> Result<()> {
    let db = database("sqlite::memory:").await?;
    crate::auth::db::upsert_user(&db, "preserved-user").await?;
    for table in [
        "managed_file_execution_inputs",
        "managed_file_chunks",
        "managed_file_operations",
        "managed_file_usage",
        "managed_files",
        crate::db::migration::sandbox_containers::TABLE,
    ] {
        db.execute_unprepared(&format!("DROP TABLE {table}"))
            .await?;
    }
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE seaql_migrations SET version=?",
        [crate::db::store_format::PRE_FILES_SQLITE.into()],
    ))
    .await?;
    crate::db::run_migrations(&db).await?;
    ensure!(
        crate::db::store_format::inspect(&db).await? == crate::db::store_format::State::Current
    );
    ensure!(
        db.query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT 1 FROM users WHERE id='preserved-user'"
        ))
        .await?
        .is_some()
    );
    Ok(())
}

#[test]
fn media_keeps_native_bytes_and_refuses_mislabeled_or_animated_inputs() -> Result<()> {
    ensure!(
        super::media::validate(b"%PDF-1.7\nopaque", Some("application/pdf"))? == "application/pdf"
    );
    ensure!(super::media::validate("中文 text".as_bytes(), Some("text/plain"))? == "text/plain");
    ensure!(super::media::validate(b"text", Some("application/pdf")).is_err());
    ensure!(super::media::validate(&[0, 1, 2], None).is_err());
    let image = image::DynamicImage::new_rgba8(2, 2);
    for (format, mime) in [
        (image::ImageFormat::Png, "image/png"),
        (image::ImageFormat::WebP, "image/webp"),
    ] {
        let mut buffer = std::io::Cursor::new(Vec::new());
        image.write_to(&mut buffer, format)?;
        ensure!(super::media::validate(buffer.get_ref(), Some(mime))? == mime);
    }
    let mut jpeg = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2).write_to(&mut jpeg, image::ImageFormat::Jpeg)?;
    ensure!(super::media::validate(jpeg.get_ref(), Some("image/jpeg"))? == "image/jpeg");
    for count in [1, 2] {
        let mut gif = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif);
            for _ in 0..count {
                encoder.encode_frame(image::Frame::new(image.to_rgba8()))?;
            }
        }
        ensure!(super::media::validate(&gif, Some("image/gif")).is_ok() == (count == 1));
    }
    Ok(())
}

#[tokio::test]
async fn prepared_manifest_is_immutable_and_admission_rechecks_deletion() -> Result<()> {
    use sea_orm::TransactionTrait;
    let db = database("sqlite::memory:").await?;
    let store = Store::new(db.clone(), FilesConfig::default());
    let file = store.upload("owner", upload(b"original", None)).await?;
    let mut manifest = super::input::Manifest {
        owner: "owner".into(),
        files: vec![file.clone()],
    };
    let tx = db.begin().await?;
    Store::validate_manifest(&tx, &manifest).await?;
    tx.commit().await?;
    manifest.files[0].digest = "wrong".into();
    let tx = db.begin().await?;
    ensure!(Store::validate_manifest(&tx, &manifest).await.is_err());
    tx.rollback().await?;
    manifest.files[0] = file.clone();
    let original = store.content("owner", &file.id).await?.1;
    store.delete("owner", &file.id).await?;
    let tx = db.begin().await?;
    ensure!(
        Store::validate_manifest(&tx, &manifest)
            .await
            .err()
            .context("deleted file admitted")?
            .status
            == http::StatusCode::NOT_FOUND
    );
    tx.rollback().await?;
    ensure!(original == b"original");
    Ok(())
}

#[tokio::test]
async fn corrupted_original_is_never_used_for_inference() -> Result<()> {
    let db = database("sqlite::memory:").await?;
    let store = Store::new(db.clone(), FilesConfig::default());
    let file = store.upload("owner", upload(b"original", None)).await?;
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE managed_file_chunks SET body=? WHERE file_id=?",
        [vec![b'X'; 8].into(), file.id.clone().into()],
    ))
    .await?;
    ensure!(
        store
            .content("owner", &file.id)
            .await
            .err()
            .context("corrupted file accepted")?
            .status
            == http::StatusCode::SERVICE_UNAVAILABLE
    );
    Ok(())
}

#[tokio::test]
async fn multipart_framework_limit_returns_413_without_publication() -> Result<()> {
    let db = database("sqlite::memory:").await?;
    let config = FilesConfig {
        max_file_bytes: 16,
        ..Default::default()
    };
    let service = Service::new(db.clone(), config, true)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let server = Server {
        url: format!("http://{}", listener.local_addr()?),
        task: tokio::spawn(
            async move { axum::serve(listener, service.mount(Router::new())).await },
        ),
    };
    let response = reqwest::Client::new()
        .post(format!("{}/v1/files", server.url))
        .header(
            "content-type",
            "multipart/form-data; boundary=files-boundary",
        )
        .body(multipart("report.txt", &vec![b'x'; 20 * 1024], true))
        .send()
        .await?;
    ensure!(response.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    ensure!(response.json::<Value>().await?["error"]["code"] == "file_too_large");
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT count(*) AS count FROM managed_files",
        ))
        .await?
        .context("file count")?;
    ensure!(row.try_get::<i64>("", "count")? == 0);
    Ok(())
}

#[tokio::test]
async fn cleanup_uses_exact_reserved_prefix_and_progresses_with_large_expirations() -> Result<()> {
    use sea_orm::TransactionTrait;
    let db = database("sqlite::memory:").await?;
    let store = Store::new(db.clone(), FilesConfig::default());
    for index in 0..32 {
        store
            .upload("owner", upload(b"x", Some(&format!("cleanup-{index}"))))
            .await?;
    }
    // Model a backlog of 32 maximum-size originals without allocating a GiB.
    // Cleanup uses metadata and deletes chunks; content reads still verify bytes.
    db.execute_unprepared("UPDATE managed_files SET bytes=33554432,expires_at=1; UPDATE managed_file_usage SET bytes=1073741824;").await?;
    let now = chrono::Utc::now().timestamp();
    let batch = store.maintenance_batch(now).await?;
    ensure!(batch.encoded_bytes() < 34 * 1024 * 1024);
    let tx = db.begin().await?;
    store.maintain_on(&tx, now, &batch).await?;
    tx.commit().await?;
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT count(*) AS count FROM managed_files WHERE deleted_at IS NOT NULL",
        ))
        .await?
        .context("expired count")?;
    ensure!(row.try_get::<i64>("", "count")? == 1);
    // The same deterministic prefix is used for reservation and execution.
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT deleted_at FROM managed_files ORDER BY created_at,owner,id LIMIT 1",
        ))
        .await?
        .context("first file")?;
    ensure!(row.try_get::<Option<i64>>("", "deleted_at")?.is_some());
    store.maintain().await?;
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT count(*) AS count FROM managed_files WHERE deleted_at IS NOT NULL",
        ))
        .await?
        .context("expired count")?;
    ensure!(row.try_get::<i64>("", "count")? == 2);
    Ok(())
}
