use axum::Router;
use axum::response::Html;
use axum::routing::get;
use serde_json::json;
use tokio::net::TcpListener;

use phantomless::db::{CreateJob, Db};
use phantomless::engine::http::HttpConfig;
use phantomless::engine::{Engine, Template};
use phantomless::templates::builtin_templates;
use phantomless::templates::company_enricher::CompanyEnricherTemplate;
use phantomless::templates::css_scraper::CssScraperTemplate;

#[test]
fn validates_css_scraper_config() {
    let tpl = CssScraperTemplate;

    assert!(
        tpl.validate_config(&json!({
            "urls": ["https://example.com"],
            "item_selector": "[[[bad",
            "fields": { "title": "h1" }
        }))
        .is_err()
    );

    assert!(
        tpl.validate_config(&json!({
            "urls": ["https://example.com"],
            "item_selector": "article",
            "fields": {}
        }))
        .is_err()
    );

    assert!(
        tpl.validate_config(&json!({
            "urls": ["https://example.com"],
            "item_selector": "tr.athing",
            "fields": {
                "title": ".titleline > a",
                "link": ".titleline > a@href"
            }
        }))
        .is_ok()
    );
}

#[test]
fn validates_company_enricher_config() {
    let tpl = CompanyEnricherTemplate;
    assert!(tpl.validate_config(&json!({ "urls": [] })).is_err());
    assert!(
        tpl.validate_config(&json!({
            "urls": ["https://example.com"],
            "follow_contact_links": true,
            "max_pages_per_domain": 3
        }))
        .is_ok()
    );
}

#[tokio::test]
async fn css_scraper_extracts_rows_and_resolves_relative_links() {
    let mock_app = Router::new().route(
        "/news",
        get(|| async {
            Html(
                r#"
                <html>
                  <body>
                    <table>
                      <tr class="item">
                        <td class="title"><a href="/post/1">Rust 2024 Released</a></td>
                        <td class="points">420</td>
                      </tr>
                      <tr class="item">
                        <td class="title"><a href="https://example.org/post/2">Phantomless v0.1</a></td>
                        <td class="points">310</td>
                      </tr>
                    </table>
                  </body>
                </html>
                "#,
            )
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("local_addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let db = Db::connect("sqlite::memory:").await.expect("connect db");
    let engine = Engine::new(db.clone(), builtin_templates(), HttpConfig::default(), 4);

    let job = db
        .create_job(CreateJob {
            name: "News Feed".to_owned(),
            template: "css_scraper".to_owned(),
            config: json!({
                "urls": [format!("http://{addr}/news")],
                "item_selector": "tr.item",
                "fields": {
                    "title": ".title > a",
                    "link": ".title > a@href",
                    "points": ".points"
                },
                "max_items_per_url": 10
            }),
            schedule_seconds: None,
            webhook_url: None,
            proxy_url: None,
            enabled: true,
        })
        .await
        .expect("create job");

    let run = engine.execute_job(&job).await.expect("execute job");
    assert_eq!(run.status, "succeeded");
    assert_eq!(run.item_count, 2);

    let rows = db
        .list_results_for_run(&run.id)
        .await
        .expect("list results");
    assert_eq!(rows[0].data["title"], "Rust 2024 Released");
    assert_eq!(rows[0].data["link"], format!("http://{addr}/post/1"));
    assert_eq!(rows[0].data["points"], "420");
    assert_eq!(rows[1].data["title"], "Phantomless v0.1");
    assert_eq!(rows[1].data["link"], "https://example.org/post/2");

    server.abort();
}

#[tokio::test]
async fn company_enricher_extracts_meta_socials_and_contact_emails() {
    let mock_app = Router::new()
        .route(
            "/",
            get(|| async {
                Html(
                    r#"
                    <html>
                      <head>
                        <title>Acme Robotics</title>
                        <meta name="description" content="Autonomous warehouse systems." />
                      </head>
                      <body>
                        <a href="https://www.linkedin.com/company/acme-robotics/">LinkedIn</a>
                        <a href="https://github.com/acme-robotics">GitHub</a>
                        <a href="https://x.com/acmerobotics">X</a>
                        <a href="/contact">Contact</a>
                      </body>
                    </html>
                    "#,
                )
            }),
        )
        .route(
            "/contact",
            get(|| async {
                Html(r#"<html><body><a href="mailto:founders@acme.test">Email</a></body></html>"#)
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("local_addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    let db = Db::connect("sqlite::memory:").await.expect("connect db");
    let engine = Engine::new(db.clone(), builtin_templates(), HttpConfig::default(), 4);

    let job = db
        .create_job(CreateJob {
            name: "Enrich Acme".to_owned(),
            template: "company_enricher".to_owned(),
            config: json!({
                "urls": [format!("http://{addr}")],
                "follow_contact_links": true,
                "max_pages_per_domain": 3
            }),
            schedule_seconds: None,
            webhook_url: None,
            proxy_url: None,
            enabled: true,
        })
        .await
        .expect("create job");

    let run = engine.execute_job(&job).await.expect("execute job");
    assert_eq!(run.status, "succeeded");
    assert_eq!(run.item_count, 1);

    let rows = db
        .list_results_for_run(&run.id)
        .await
        .expect("list results");
    let d = &rows[0].data;
    assert_eq!(d["title"], "Acme Robotics");
    assert_eq!(d["description"], "Autonomous warehouse systems.");
    assert_eq!(d["emails"], "founders@acme.test");
    assert_eq!(
        d["linkedin"],
        "https://www.linkedin.com/company/acme-robotics"
    );
    assert_eq!(d["github"], "https://github.com/acme-robotics");
    assert_eq!(d["twitter"], "https://x.com/acmerobotics");

    server.abort();
}
