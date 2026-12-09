<p align="center">
  <img src="assets/logo.svg" alt="Phantomless logo" width="72" height="72">
</p>

<h1 align="center">Phantomless</h1>

<p align="center">
  A deterministic, HTTP-first web automation and scraping runner in Rust — built as a fast, zero-slot-limit alternative to Phantombuster.
</p>

<p align="center">
  <a href="https://github.com/HayderHekmat/phantomless/actions/workflows/ci.yml"><img src="https://github.com/HayderHekmat/phantomless/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
</p>

- **HTTP-first, headless browser when needed:** Fetches pages over `reqwest` (rustls) by default, and falls back to local Chrome/Chromium/Edge (`--headless=new --dump-dom`) per job for JS-rendered pages.
- **Deterministic CSS extraction:** Extract text or attributes (`selector@attr`), automatically resolving relative `href`/`src` URLs against the target URL.
- **Simple scheduling UI:** Single embedded HTML/JS page with zero build step. Add, pause, run, and delete jobs on fixed intervals.
- **CSV & webhook export:** RFC 4180 CSV downloads per job + JSON webhook delivery with exponential-backoff retries.
- **Cloud-ready proxy rotation:** Set `PROXY_URLS` to rotate proxies round-robin across attempts.

## Quickstart

```bash
cargo run
```

Or with Docker:

```bash
docker build -t phantomless .
docker run -p 3000:3000 -v phantomless-data:/data phantomless
```

Open `http://127.0.0.1:3000`.

### Example job

- **Target URL:** `https://news.ycombinator.com`
- **Mode:** `HTTP`
- **Item CSS selector:** `tr.athing`
- **Fields:**
  ```text
  title=.titleline > a
  link=.titleline > a@href
  ```

## Configuration

| Env var | Default | Description |
| --- | --- | --- |
| `BIND_ADDR` | `127.0.0.1:3000` | HTTP server bind address |
| `DATA_DIR` | `data` | Directory for `jobs.json` and `<job-id>.csv` outputs |
| `PROXY_URLS` | *(unset)* | Comma-separated HTTP/SOCKS proxy URLs for round-robin rotation |
| `BROWSER_BIN` | *(auto-detect)* | Explicit path to Chrome/Chromium/Edge binary for `browser` mode |

## API

| Method & Path | Description |
| --- | --- |
| `GET /` | Scheduling UI |
| `GET /api/status` | Server status & active proxy count |
| `GET /api/jobs` | List jobs and last run outcomes |
| `POST /api/jobs` | Create a job (validates URLs and CSS selectors up front) |
| `POST /api/jobs/{id}/run` | Run a job immediately |
| `POST /api/jobs/{id}/toggle` | Pause or resume a scheduled job |
| `DELETE /api/jobs/{id}` | Delete a job and its CSV output |
| `GET /api/jobs/{id}/csv` | Download the latest CSV output |

Webhook `POST` payload:

```json
{
  "job_id": "...",
  "job_name": "HN Frontpage",
  "ran_at": 1765312000,
  "headers": ["title", "link"],
  "rows": [["...", "https://..."]]
}
```

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

[AGPL-3.0](LICENSE)
