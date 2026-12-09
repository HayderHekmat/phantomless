<p align="center">
  <img src="assets/logo.svg" alt="Phantomless logo" width="72" height="72">
</p>

<h1 align="center">Phantomless</h1>

<p align="center">
  A lightweight, HTTP-first, single-binary open-source alternative to Phantombuster written in Rust.
</p>

<p align="center">
  <a href="https://github.com/HayderHekmat/phantomless/actions/workflows/ci.yml"><img src="https://github.com/HayderHekmat/phantomless/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
</p>

Phantomless runs scheduled and on-demand web extraction jobs without a headless browser, message queue, or external database. One compiled Rust binary serves the REST API, runs the background scheduler, stores results in embedded SQLite, and hosts a built-in dashboard.

## Features

- **Zero external dependencies:** Ships as a single Rust binary backed by embedded SQLite (`./data/phantomless.db`, created automatically with embedded migrations).
- **Deterministic HTTP engine:** Uses `reqwest` with `rustls`, configurable timeouts, custom User-Agent headers, optional HTTP/SOCKS5 proxies, response size guards, and bounded exponential-backoff retries.
- **Extensible template system:** Ships with three built-in HTTP templates: `email_finder`, `css_scraper`, and `company_enricher`.
- **Built-in scheduler and dashboard:** Run jobs manually or on a recurring interval, inspect run history, and preview extracted records at `/`.
- **CSV, JSON, and webhook exports:** Download any run as RFC 4180 CSV or JSON, or send run results automatically via async HTTP `POST` webhooks with retries.

## Quickstart

### Run locally with Cargo

```bash
cargo run
```

### Run with Docker Compose

```bash
docker compose up --build
```

Open **`http://127.0.0.1:3000`** in your browser.

### Try the API

```bash
# 1. Create an email_finder job
JOB_ID=$(curl -sS -X POST http://127.0.0.1:3000/api/jobs \
  -H "Content-Type: application/json" \
  -d '{
    "name": "IANA Contact Emails",
    "template": "email_finder",
    "config": {
      "urls": ["https://www.iana.org/contact"],
      "follow_contact_links": false,
      "max_pages_per_domain": 1,
      "include_mailto": true
    }
  }' | jq -r .id)

# 2. Run synchronously and grab the run ID
RUN_ID=$(curl -sS -X POST "http://127.0.0.1:3000/api/jobs/${JOB_ID}/run?sync=true" | jq -r .id)

# 3. Export extracted emails as CSV
curl -sS "http://127.0.0.1:3000/api/runs/${RUN_ID}/export?format=csv"
```

## Built-in templates

### 1. `email_finder`

Extracts deduplicated email addresses from `mailto:` links and visible page text, optionally following same-origin contact/about/team/legal pages.

```json
{
  "urls": ["https://example.com"],
  "follow_contact_links": true,
  "max_pages_per_domain": 5,
  "include_mailto": true
}
```

### 2. `css_scraper`

Extracts structured rows from any HTML page using CSS selectors and optional `@attr` attribute syntax (automatically resolving relative `href`/`src` URLs).

```json
{
  "urls": ["https://news.ycombinator.com"],
  "item_selector": "tr.athing",
  "fields": {
    "title": ".titleline > a",
    "link": ".titleline > a@href"
  },
  "max_items_per_url": 50
}
```

### 3. `company_enricher`

Fetches company homepages (and optional contact pages) to extract page title, meta description, contact emails, and LinkedIn / X / GitHub profile links.

```json
{
  "urls": ["https://www.rust-lang.org"],
  "follow_contact_links": true,
  "max_pages_per_domain": 3
}
```

## Configuration

| Environment variable | Default | Description |
| --- | --- | --- |
| `BIND_ADDR` | `0.0.0.0:3000` | HTTP server bind address |
| `DATABASE_URL` | `sqlite://./data/phantomless.db` | SQLite connection URL (file and parent directory auto-created) |
| `PROXY_URL` | *(unset)* | Optional default HTTP/HTTPS/SOCKS5 proxy URL (overridable per job) |
| `HTTP_TIMEOUT_SECS` | `15` | Per-request HTTP timeout in seconds |
| `MAX_CONCURRENT_RUNS` | `8` | Maximum concurrent job executions |
| `RUST_LOG` | `phantomless=info,sqlx=warn` | Tracing log filter |

## REST API

| Method and path | Description |
| --- | --- |
| `GET /` | Embedded web dashboard |
| `GET /health` | Server status, version, and registered templates |
| `GET /api/templates` | List available templates and default configurations |
| `GET /api/jobs` | List all jobs with their latest run summary |
| `POST /api/jobs` | Create a job (validates template config, schedule, webhook, and proxy URLs) |
| `GET /api/jobs/{id}` | Get job details and its recent runs |
| `POST /api/jobs/{id}/run` | Start a run asynchronously (`202 Accepted`), or pass `?sync=true` to wait (`200 OK`) |
| `POST /api/jobs/{id}/toggle` | Pause or resume a scheduled job |
| `DELETE /api/jobs/{id}` | Delete a job and its associated runs and results |
| `GET /api/jobs/{id}/runs` | List recent runs for a job |
| `GET /api/runs/{run_id}` | Get run metadata and extracted results |
| `GET /api/runs/{run_id}/export?format=csv\|json` | Download run results as CSV or JSON |

### Webhook payload

When `webhook_url` is configured on a job, Phantomless sends a JSON `POST` request with header `X-Phantomless-Event: run.completed`:

```json
{
  "job_id": "...",
  "job_name": "Acme Email Discovery",
  "template": "email_finder",
  "run_id": "...",
  "status": "succeeded",
  "started_at": "2026-12-09T21:12:24Z",
  "finished_at": "2026-12-09T21:12:25Z",
  "item_count": 2,
  "results": [
    {
      "email": "hello@acme.test",
      "domain": "acme.test",
      "source_url": "https://acme.test",
      "source_type": "mailto"
    }
  ]
}
```

## Project structure

```text
phantomless/
├── Cargo.toml
├── Dockerfile
├── docker-compose.yml
├── migrations/
│   └── 001_init.sql
├── src/
│   ├── main.rs            # Server startup, DB init, background scheduler loop
│   ├── lib.rs             # Library exports
│   ├── db.rs              # SQLite queries & models (Job, Run, RunResult)
│   ├── engine/
│   │   ├── mod.rs         # Template trait & execution dispatcher
│   │   └── http.rs        # Reqwest client builder (timeouts, custom UA, optional proxy)
│   ├── templates/
│   │   ├── mod.rs
│   │   └── email_finder.rs
│   ├── export.rs          # JSON/CSV serialization + async Webhook POST delivery
│   ├── api.rs             # Axum REST routes + embedded HTML UI route
│   └── ui.html            # Single-file embedded dashboard
└── tests/
    └── email_finder_test.rs
```

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

[AGPL-3.0](LICENSE)
