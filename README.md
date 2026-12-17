# vetrina

Keeps a Jellyfin 12 library looking alive: rotating posters, seasonal collections and curated weekly shelves. It runs as a small scheduler in its own container and talks to Jellyfin only through its REST API.

The only destructive thing vetrina can ever do is delete a collection that it created itself. It never deletes media, never touches libraries that are not allow-listed, and in dry-run mode it sends no changes at all.

## Commands

```
vetrina [--config <path>] <command>

run [--dry-run]              run the scheduler until SIGTERM or SIGINT
once <job|all> [--dry-run]   run one job, or every enabled scheduled job, now and print the report
jobs                         list the jobs, their schedules and next run times
check                        validate the config and the connection to Jellyfin
health                       exit 0 when the daemon heartbeat is fresh
--version                    print the version
```

`once <job>` runs a job even when its module is disabled, which is the way to try a module before enabling it. `once all` runs only enabled jobs that have a schedule. Manual jobs have no schedule, show up as `manual` in `jobs`, and run only through `once <job>`. `--dry-run` forces dry-run for that invocation; `dry_run = true` in the config forces it everywhere.

Jobs: `posters`, `seasons`, `curator.classify`, `curator.shelves`. Jobs never overlap: the daemon runs them one at a time, and `once` refuses to start while another job holds the state directory.

## Configuration

The config file is TOML, read from `--config`, else `$VETRINA_CONFIG`, else `/config/vetrina.toml`. Unknown keys are errors, and every error names the key and line. See `vetrina.example.toml`.

| Key | Default | Meaning |
| --- | --- | --- |
| `timezone` | `UTC` | IANA zone used for schedules and seasonal dates; the zone database is built in |
| `state_dir` | `/state` | where state, locks and the heartbeat live; the only path vetrina writes to |
| `dry_run` | `false` | log every change instead of making it |
| `jellyfin.url` | required | server address, for example `http://jellyfin:8096` |
| `jellyfin.libraries` | required | library names vetrina may read and change, for example `["Movies", "Shows"]` |
| `jellyfin.concurrency` | `4` | requests in flight to Jellyfin at once (1 to 16) |
| `jellyfin.page_size` | `200` | items per page when walking a library (1 to 1000) |
| `http.timeout_secs` | `30` | total timeout of one HTTP request |
| `http.connect_timeout_secs` | `10` | connect timeout |
| `http.retries` | `3` | retries on 429, 5xx and network errors, with jittered exponential backoff |
| `posters.enabled` | `false` | enable poster rotation |
| `posters.schedule` | `30 4 * * *` | cron expression, five fields, in `timezone` |
| `seasons.enabled` | `false` | enable seasonal collections |
| `seasons.schedule` | `0 5 * * *` | cron expression |
| `seasons.min_confidence` | `0.7` | lowest classifier confidence that puts a title into a season (0 to 1) |
| `seasons.min_items` | `3` | a season's collection exists only while it has at least this many titles |
| `seasons.list_cache_hours` | `24` | how long a fetched MDBList list is reused before it is fetched again |
| `seasons.season` | none | the seasons, as `[[seasons.season]]` tables, see below |
| `curator.enabled` | `false` | enable the LLM curator |
| `curator.classify_schedule` | `0 3 * * *` | when titles are classified into seasons |
| `curator.shelves_schedule` | `30 5 * * 1` | when weekly shelves are rebuilt |

Each season has a `key` (lowercase letters, digits and dashes, unique), a `name` (the collection name people see) and an optional `hint` describing what belongs in it, which the curator hands to its classifier. The `seasons` job keeps one collection per season: it exists while today, in `timezone`, falls inside the season's `window`, and holds the movies and series of the allow-listed libraries that match any of the season's sources.

| Key | Meaning |
| --- | --- |
| `window` | `MM-DD..MM-DD`, both days included, may wrap the new year (`12-01..01-06`); either end may instead be relative to Easter Sunday (`easter-14..easter+1`, at most 180 days away); a season without a window is never active |
| `lists` | MDBList lists by id (`8113`) or `user/slug` (`"hdlists/christmas-movies"`), matched by IMDb or TMDB id |
| `tags` | item tags, matched case-insensitively |
| `include` | titles that always belong, matched case-insensitively against the title or original title, optionally with the year: `"Home Alone (1990)"` |
| `exclude` | titles that never belong, same form; wins over every source |

Titles the curator classified into the season with at least `min_confidence` belong too. The collection is created when the season opens, kept in step with its sources and deleted when the season closes or drops below `min_items`; renaming a season replaces its collection, and a collection someone else created with the same name is left alone and reported. A failing source never shrinks a collection: a list that cannot be fetched falls back to its last cached copy, and a season with a source that has no usable data at all is left exactly as it is for that run. Lists are cached in `seasons/lists.json`, also in dry-run, and fetched again only after `list_cache_hours`, at one request per 1000 titles.

```toml
[[seasons.season]]
key = "christmas"
name = "Christmas"
hint = "Christmas and winter holiday films: Santa, snow, family gatherings, end of year"
window = "12-01..01-06"
lists = [8113]
tags = ["christmas"]
include = ["Die Hard (1988)"]
exclude = ["Gremlins 2: The New Batch"]

[[seasons.season]]
key = "easter"
name = "Easter"
hint = "Easter and spring films: bunnies, egg hunts, Holy Week, Passover"
window = "easter-14..easter+1"
tags = ["easter", "easter bunny"]
```

Secrets come only from the environment and are never printed:

| Variable | Used by |
| --- | --- |
| `VETRINA_JELLYFIN_API_KEY` | everything that talks to Jellyfin (required for `run`, `once`, `check`) |
| `VETRINA_MDBLIST_API_KEY` | seasons |
| `VETRINA_LLM_API_KEY` | curator, optional for local OpenAI compatible servers |

Logging goes to stderr. `VETRINA_LOG` sets the level, either one level (`debug`) or per target (`info,vetrina::jellyfin=debug`); the default is `info`.

## Docker Compose

```yaml
services:
  vetrina:
    image: ghcr.io/tatoalo/vetrina:latest
    container_name: vetrina
    restart: unless-stopped
    read_only: true
    environment:
      VETRINA_JELLYFIN_API_KEY: ${VETRINA_JELLYFIN_API_KEY}
      VETRINA_MDBLIST_API_KEY: ${VETRINA_MDBLIST_API_KEY}
      VETRINA_LLM_API_KEY: ${VETRINA_LLM_API_KEY}
    volumes:
      - ./vetrina/vetrina.toml:/config/vetrina.toml:ro
      - ./vetrina/state:/state
```

The image is built `FROM scratch`, runs as uid 1000 and needs only `/state` to be writable, so the state directory on the host must belong to uid 1000. It has a built-in health check (`vetrina health`). Run one job by hand with `docker exec vetrina /vetrina once posters --dry-run`.

## State

Everything vetrina remembers lives in `state_dir` as JSON written atomically: module state, `verdicts.json` (the curator's season classifications that the seasons module reads), `.owned-collections.json` (the collections vetrina created and is therefore allowed to delete), the lock files and the heartbeat. A collection counts as vetrina's only while both its id and the creation time Jellyfin reported for it still match; Jellyfin reuses the id when a collection is recreated under the same name, so a collection someone deletes and recreates by hand is never touched. Deleting the directory makes vetrina forget which collections it owns; it will then refuse to change or delete them.

## Development

The project is a single Rust package. Shared code lives in `src/` and each feature module owns one directory, `src/posters`, `src/seasons` and `src/curator`. A module exposes a `Config` (its TOML table) and `jobs(&Config) -> Vec<JobSpec>`; a job is an async function `fn(&Context) -> anyhow::Result<Report>`. Modules reach Jellyfin through `ctx.jellyfin()`, walk the allow-listed libraries with `ctx.jellyfin().scan(...)`, keep state with `ctx.state()` and call other services through `ctx.http()`.

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The end-to-end tests in `tests/e2e.rs` run against a real, disposable Jellyfin 12 server and are skipped unless `VETRINA_E2E_JELLYFIN_URL` and `VETRINA_E2E_JELLYFIN_API_KEY` are set; `VETRINA_E2E_LIBRARIES` (default `Movies,Shows`) names the libraries to allow-list. They create and delete a collection and swap one poster and restore it, so never point them at a server you care about.

Merges to `main` that touch the code are released automatically as `vYYYY.MM.DD` (with `.1`, `.2` for later releases on the same day) and pushed to `ghcr.io/tatoalo/vetrina` with the same version and `latest`.
