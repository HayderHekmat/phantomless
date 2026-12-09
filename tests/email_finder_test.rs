use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Html;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use phantomless::db::{CreateJob, Db};
use phantomless::engine::http::HttpConfig;
use phantomless::engine::{Engine, Template};
use phantomless::export::{WebhookPayload, results_to_csv, results_to_json};
use phantomless::templates::builtin_templates;
use phantomless::templates::email_finder::{EmailFinderTemplate, extract_emails_from_html};

#[test]
fn extracts_mailto_and_text_emails_and_filters_assets() {
    let html = r#"
        <html>
          <head>
            <script>const ignored = "script@acme.test";</script>
          </head>
          <body>
            <a href="mailto:Sales@Acme.Test?subject=Hello">Email Sales</a>
            <p>Reach us at support@acme.test or sales@acme.test.</p>
            <img src="hero@2x.png" alt="hero@2x.png" />
            <p>Also ignore icon@3x.svg and bundle@1.js.</p>
          </body>
        </html>
    "#;

    let records = extract_emails_from_html(html, "https://acme.test", true);
    assert_eq!(records.len(), 2);

    assert_eq!(records[0].email, "sales@acme.test");
    assert_eq!(records[0].domain, "acme.test");
    assert_eq!(records[0].source_type, "mailto");

    assert_eq!(records[1].email, "support@acme.test");
    assert_eq!(records[1].domain, "acme.test");
    assert_eq!(records[1].source_type, "text");
}

#[test]
fn validates_email_finder_config() {
    let tpl = EmailFinderTemplate;

    assert!(tpl.validate_config(&json!({ "urls": [] })).is_err());
    assert!(
        tpl.validate_config(&json!({ "urls": ["ftp://example.com"] }))
            .is_err()
    );
    assert!(
        tpl.validate_config(&json!({
            "urls": ["https://example.com"],
            "max_pages_per_domain": 0
        }))
        .is_err()
    );
    assert!(
        tpl.validate_config(&json!({
            "urls": ["https://example.com"],
            "follow_contact_links": true,
            "max_pages_per_domain": 5
        }))
        .is_ok()
    );
}

#[tokio::test]
async fn end_to_end_email_finder_crawls_contact_persists_sqlite_and_delivers_webhook() {
    let received_webhooks: Arc<Mutex<Vec<WebhookPayload>>> = Arc::new(Mutex::new(Vec::new()));

    let mock_app = Router::new()
        .route(
            "/",
            get(|| async {
                Html(
                    r#"
                    <html>
                      <body>
                        <h1>Acme Corp</h1>
                        <a href="mailto:hello@acme.test?subject=Hi">Say hi</a>
                        <a href="/contact">Contact Us</a>
                        <a href="https://external.invalid/contact">External</a>
                      </body>
                    </html>
                    "#,
                )
            }),
        )
        .route(
            "/contact",
            get(|| async {
                Html(
                    r#"
                    <html>
                      <body>
                        <p>Support: support@acme.test</p>
                        <p>Duplicate: HELLO@acme.test</p>
                        <p>Asset false positive: logo@2x.png</p>
                      </body>
                    </html>
                    "#,
                )
            }),
        )
        .route(
            "/webhook",
            post(
                |State(store): State<Arc<Mutex<Vec<WebhookPayload>>>>,
                 Json(payload): Json<WebhookPayload>| async move {
                    store.lock().await.push(payload);
                    StatusCode::OK
                },
            ),
        )
        .with_state(received_webhooks.clone());

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("mock server local_addr");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let base_url = format!("http://{addr}");
    let db = Db::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    let engine = Engine::new(db.clone(), builtin_templates(), HttpConfig::default(), 4);

    let job = db
        .create_job(CreateJob {
            name: "Acme Email Discovery".to_owned(),
            template: "email_finder".to_owned(),
            config: json!({
                "urls": [base_url],
                "follow_contact_links": true,
                "max_pages_per_domain": 5,
                "include_mailto": true
            }),
            schedule_seconds: None,
            webhook_url: Some(format!("http://{addr}/webhook")),
            proxy_url: None,
            enabled: true,
        })
        .await
        .expect("create job");

    let run = engine.execute_job(&job).await.expect("execute job");
    assert_eq!(run.status, "succeeded");
    assert_eq!(run.item_count, 2);
    assert_eq!(run.webhook_status.as_deref(), Some("delivered (200)"));

    let rows = db
        .list_results_for_run(&run.id)
        .await
        .expect("list run results");
    assert_eq!(rows.len(), 2);

    let items: Vec<serde_json::Value> = rows.into_iter().map(|r| r.data).collect();
    assert_eq!(items[0]["email"], "hello@acme.test");
    assert_eq!(items[0]["source_type"], "mailto");
    assert_eq!(items[1]["email"], "support@acme.test");
    assert_eq!(items[1]["source_type"], "text");

    // Verify CSV and JSON export output
    let csv_out = results_to_csv(&items).expect("csv export");
    assert!(csv_out.starts_with("domain,email,source_type,source_url"));
    assert!(csv_out.contains("hello@acme.test"));
    assert!(csv_out.contains("support@acme.test"));

    let json_out = results_to_json(&items).expect("json export");
    assert!(json_out.contains("hello@acme.test"));

    // Verify webhook payload was received
    let delivered = received_webhooks.lock().await;
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].job_id, job.id);
    assert_eq!(delivered[0].run_id, run.id);
    assert_eq!(delivered[0].item_count, 2);
    assert_eq!(delivered[0].results.len(), 2);

    server_handle.abort();
}
