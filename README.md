# vetrina

Keeps a Jellyfin 12 library looking alive: rotating posters, seasonal collections and curated weekly shelves. It runs as a small scheduler in its own container and talks to Jellyfin only through its REST API.

The only destructive thing vetrina can ever do is delete a collection that the same module created. It never deletes media, never touches libraries that are not allow-listed, and in dry-run mode it sends no changes at all.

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

Jobs: `posters`, `seasons`, `curator.classify`, `curator.shelves`, and the manual job `posters.restore`. Jobs never overlap: the daemon runs them one at a time, and `once` refuses to start while another job holds the state directory.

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
| `posters.cooldown_days` | `7` | calendar days before the same title is changed again, or tried again after a failed change (1 to 3650) |
| `posters.max_per_run` | `25` | most titles changed, and most artwork lookups, per run (1 to 1000) |
| `posters.pool_size` | `8` | candidate posters kept per title (2 to 50) |
| `posters.pool_refresh_days` | `30` | age in days after which a title's candidates are fetched again (1 to 3650) |
| `posters.languages` | `["en", ""]` | poster languages as two or three letter codes, `""` meaning textless; the first two share the pool three to one, later ones only fill places the first two leave empty |
| `posters.min_width` | `600` | narrowest poster accepted, in pixels (0 to 10000); posters of unknown width are dropped |
| `posters.skip_tag` | `vetrina-skip` | titles carrying this Jellyfin tag are never changed; `""` turns it off |
| `seasons.enabled` | `false` | enable seasonal collections |
| `seasons.schedule` | `0 5 * * *` | cron expression |
| `seasons.min_confidence` | `0.7` | lowest classifier confidence that puts a title into a season (0 to 1) |
| `seasons.min_items` | `3` | a season's collection exists only while it has at least this many titles |
| `seasons.list_cache_hours` | `24` | how long a fetched MDBList list is reused before it is fetched again |
| `seasons.season` | none | the seasons, as `[[seasons.season]]` tables, see below |
| `curator.enabled` | `false` | enable the LLM curator |
| `curator.classify_enabled` | `true` | schedule `curator.classify`; when false it runs only through `once` |
| `curator.classify_schedule` | `0 3 * * *` | when titles are classified into seasons |
| `curator.shelves_enabled` | `true` | schedule `curator.shelves`; when false it runs only through `once` |
| `curator.shelves_schedule` | `30 5 * * 1` | when weekly shelves are rebuilt |
| `curator.base_url` | required | root of an OpenAI compatible API, for example `https://openrouter.ai/api/v1` or `http://ollama:11434/v1`; `/chat/completions` is appended |
| `curator.model` | required | model name sent to that API |
| `curator.timeout_secs` | `120` | timeout of one model request (1 to 3600) |
| `curator.max_tokens` | unset | sent only when set (16 to 1000000) |
| `curator.temperature` | unset | sent only when set (0 to 2) |
| `curator.max_requests` | `20` | hard cap on model requests per job run, including format fallbacks and the one-time correction request (1 to 1000); 429 and 503 answers are retried up to `http.retries` times without counting |
| `curator.classify_batch_size` | `25` | titles per classify request (1 to 200) |
| `curator.shelf_count` | `4` | shelves built each week (1 to 12) |
| `curator.shelf_min_titles` | `6` | shelves with fewer valid titles are dropped (1 to 100) |
| `curator.shelf_max_titles` | `20` | longer shelves are cut (`shelf_min_titles` to 100) |
| `curator.shelf_prefix` | `""` | prepended to every shelf's collection name (at most 40 characters) |
| `curator.shelf_language` | `English` | language of the shelf names |
| `curator.shelf_catalogue_limit` | `600` | above this many titles, a sample that changes weekly is sent instead of the whole catalogue (up to 5000) |
| `curator.headers` | empty | table of extra HTTP headers sent with every model request, name to value (at most 16; refused are the headers vetrina sets itself, `authorization`, `content-type`, `content-length`, `host` and `user-agent`, and the connection, transfer and proxy headers such as `connection`, `transfer-encoding`, `te`, `upgrade` or `proxy-authorization`) |
| `web.enabled` | `false` | serve the read-only dashboard from `run`, in the same process |
| `web.listen` | `0.0.0.0:8080` | address and port the dashboard listens on; `run` stops at startup if it cannot listen there |

### Posters

The `posters` job gives each movie and series a small pool of alternative posters from Jellyfin's own artwork providers and moves a few titles to their next poster on every run. The pool mixes providers and languages: within one language the providers take turns, each offering its best-rated or largest poster first, and the pool holds three posters in the first of `languages` for each one in the second, using later languages only when those two run short. If the new poster looks like the one that was on display before the run, judged by the BlurHash Jellyfin keeps for every image, vetrina moves on to the pool's next poster at once, trying at most three posters per title per run, and these extra tries do not count against `max_per_run`. A dry-run cannot tell what a poster will look like, so it lists the first candidate. Before a title is changed for the first time its original poster is saved in `posters/originals`, about 1 MB per title, exactly as Jellyfin stores it, and nothing is changed unless that copy is on disk; a title for which Jellyfin only returns a converted copy is left alone. Locked titles, titles without a poster and titles carrying `skip_tag` are never changed, and a title whose posters exist only in languages outside `languages` is skipped. vetrina remembers the size and a checksum of every poster it sets. When a title's poster tag changes it reads the poster once: if the content is still vetrina's (for example a file whose time changed before a library scan) nothing happened; if it differs, someone changed it by hand, and vetrina reports it once as `keep` and never rotates that title again. The saved original stays on disk until `posters.restore` or the 30-day rule removes it. If vetrina stops in the middle of a change, or cannot read back the poster it set, the next run reads the poster and records it as vetrina's, and `posters.restore` puts the original back. A title for which vetrina has no such record is treated the same way on a tag change: rotation stops and the original is kept. A title whose change fails waits a full cooldown before vetrina tries it again. A title that disappears from the server is forgotten, with its saved original, only after it has been missing on every run for 30 days; if it comes back in the meantime nothing is lost. A dry-run downloads the current poster of each title it would change, to report only changes a live run could make.

`vetrina once posters.restore` puts every saved original back, except where the poster's content is no longer the one vetrina set (changed by hand: left as it is, reported as `keep`, original dropped); a poster whose tag changed but whose content did not is restored. A title it cannot judge (no record of what vetrina set, or the poster cannot be read) is left as it is and reported as an error, and keeps its original and state so restore can be run again. Every other title is forgotten, kept ones included. If `posters/state.json` is missing or unreadable it still restores, but cannot tell which posters were changed by hand and restores them all. Disable `posters` first, or the next run starts rotating again.

### Seasons

Each season has a `key` (lowercase letters, digits and dashes, unique), a `name` (the collection name people see) and an optional `hint` describing what belongs in it, which the curator hands to its classifier, and to the shelves job while the season is on screen. The `seasons` job keeps one collection per season: it exists while today, in `timezone`, falls inside the season's `window`, and holds the movies and series of the allow-listed libraries that match any of the season's sources.

| Key | Meaning |
| --- | --- |
| `window` | `MM-DD..MM-DD`, both days included, only a window of two fixed dates may wrap the new year (`12-01..01-06`); either end may instead be relative to Easter Sunday (`easter-14..easter+1`, at most 180 days away), and such a window that would start after it ends in some year stays closed that year; a window that would never open is rejected when the config loads; a season without a window is never active |
| `lists` | MDBList lists by id (`8113`) or `user/slug` (`"hdlists/christmas-movies"`), matched by IMDb or TMDB id |
| `tags` | item tags, matched case-insensitively |
| `include` | titles that always belong, matched case-insensitively against the title or original title, optionally with the year: `"Home Alone (1990)"` |
| `exclude` | titles that never belong, same form; wins over every source |

Titles the curator classified into the season with at least `min_confidence` belong too. The collection is created when the season opens, kept in step with its sources and deleted when the season closes or drops below `min_items`; renaming a season replaces its collection, and a collection someone else created with the same name is left alone and reported. A failing source never shrinks a collection: a list that cannot be fetched, or comes back without any titles, falls back to its last cached copy, and a season with a source that has no usable data at all is left exactly as it is for that run. Lists are cached in `seasons/lists.json`, also in dry-run, and fetched again only after `list_cache_hours`, at one request per 1000 titles.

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

### Curator

The curator asks a language model for judgement. It is off by default and needs `base_url` and `model`. It speaks the OpenAI Chat Completions format and nothing else, so any compatible server works. Besides the configured season names and hints, only the title, original title, year, kind, genres and a shortened overview of each title are sent to the model; never ids, paths, tags, users or watch data. Answers are requested as strict JSON, falling back to plain JSON mode and then to a plain prompt on servers that do not support it, and are checked locally: the model can only ever refer to titles it was shown. Some providers want an extra header on every request, for example OpenCode Go (`https://opencode.ai/inference/go/openai/v1`) refuses requests without `x-opencode-session`, which `[curator.headers]` adds; header values are not treated as secrets and may appear in logs, so keys belong in `VETRINA_LLM_API_KEY`, never there.

`curator.classify` judges how well each title fits each configured season and writes `verdicts.json`, which the seasons module reads. Answers are cached per title and asked again only when the title's metadata, the seasons, the model or the prompt change; a large library is worked through over several runs, `max_requests` at a time. If its cache or `verdicts.json` cannot be read, the job stops and names the file to delete; titles whose cached answer was lost keep their previous verdicts until they are asked again, so a lost cache never shrinks a season. A dry-run still asks the model and caches the answers, but does not write `verdicts.json`.

`curator.shelves` asks for `shelf_count` themed shelves, creates them as collections first and then retires only as many of the oldest shelves as needed to stay at `shelf_count`, never more than it just created, so a week with fewer usable shelves keeps some of the older ones. Seasons on screen at the time, with the seasons module enabled and today inside their window, are named to the model with their hints, so it does not build a shelf on the same theme or fill one mostly with their titles; a single seasonal title on a shelf with another theme is still fine. When the model fails or returns nothing usable, the current shelves stay. Shelf names never contain `" < > | : * ? \ /`.

### Dashboard

With `web.enabled = true`, `vetrina run` also serves a small read-only dashboard: health and next runs, the posters just changed with what they replaced, the titles due at the next run with the poster each will try first, a two-week forecast, the seasons and their collections, where posters come from, this week's shelves, the run history with its errors, a page per title (its pool, saved original, history, seasons and shelves) and a wall of every title with its state and due day.

It answers only GET and HEAD, reads Jellyfin through a dry-run client and never writes state. It has no login of its own: put it behind a reverse proxy that authenticates, or leave its port unpublished, because anyone who can reach it can read everything it shows. API keys and model headers are never in its answers. Its routes live at the root and the page uses relative addresses, so a proxy may serve it under a path prefix it strips. Every image comes through vetrina: the poster on display is resized by Jellyfin, and a remote poster is fetched only when vetrina already holds its address in its state. When Jellyfin cannot be reached the dashboard still answers from state alone and says so, without title names.

### Secrets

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

Everything vetrina remembers lives in `state_dir` as JSON written atomically: module state, `journal.json` (the last 500 job runs, scheduled or started by hand and dry runs included, with their changes, at most 250 per run and 10000 in all, and their errors; a journal that cannot be written is logged and never fails a job), `verdicts.json` (the curator's season classifications that the seasons module reads), `.owned-collections.json` (the collections each module created and is therefore allowed to change and delete), the lock files and the heartbeat. Ownership is per module: seasons never touches a shelf and the curator never touches a season. A collection counts as a module's own only while both its id and the creation time Jellyfin reported for it still match; Jellyfin derives the id from the collection's folder name and reuses it when a collection is recreated under the same name, so a collection someone deletes and recreates by hand is never touched, and vetrina refuses to create a collection whose name would land on the folder of an existing one. A creation is recorded before the request is sent, so one that is interrupted is claimed on the next run, but only if a collection with exactly that folder name appeared while the request could still have been processed and holds nothing but the titles vetrina asked for; a creation Jellyfin refused outright is forgotten at once. vetrina waits a few seconds after its last change before deleting a collection; if Jellyfin still leaves the folder on disk, the delete is reported as failed with the folder's path and the collection stays on record, so a later run can delete it if a scan brings it back. Deleting the directory makes vetrina forget which collections it owns; it will then refuse to change or delete them.

## Development

The project is a single Rust package. Shared code lives in `src/` and each feature module owns one directory, `src/posters`, `src/seasons` and `src/curator`. A module exposes a `Config` (its TOML table) and `jobs(&Config) -> Vec<JobSpec>`; a job is an async function `fn(&Context) -> anyhow::Result<Report>`. Modules reach Jellyfin through `ctx.jellyfin()`, a client scoped to the module that treats only that module's collections as owned, walk the allow-listed libraries with `ctx.jellyfin().scan(...)`, keep state with `ctx.state()` and call other services through `ctx.http()`.

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The end-to-end tests in `tests/e2e*.rs` run against a real, disposable Jellyfin 12 server and are skipped unless `VETRINA_E2E_JELLYFIN_URL` and `VETRINA_E2E_JELLYFIN_API_KEY` are set; `VETRINA_E2E_LIBRARIES` (default `Movies,Shows`) names the libraries to allow-list. The seasons test also needs `VETRINA_E2E_MDBLIST_API_KEY`, and the curator tests bring their own mock model. They create and delete collections and swap posters and restore them, so never point them at a server you care about.

Merges to `main` that touch the code are released automatically as `vYYYY.MM.DD` (with `.1`, `.2` for later releases on the same day) and pushed to `ghcr.io/tatoalo/vetrina` with the same version and `latest`, with release notes generated from the merged pull requests. Each workflow runs on the runner that a repository variable names: `RELEASE_RUNNER` for the release, `CI_RUNNER` for the checks on pull requests. The value is `ubuntu-latest` for GitHub's own runners or the label of a self-hosted one. Without the variable the job is skipped, which switches that workflow off.
