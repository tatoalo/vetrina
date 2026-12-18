# vetrina

vetrina keeps a Jellyfin 12 library looking alive. It runs as a small scheduler in its own container and talks to Jellyfin only through its REST API.

![The dashboard page of one title](docs/dashboard.webp)

## What it does

- Rotating posters: each movie and series gets a pool of alternative posters from Jellyfin's own artwork providers, and a few titles move to their next poster on every run. Copies of the same artwork (another size, crop or title language) are set aside and the best one stays, so every change is a visibly different poster.
- Seasonal collections: one collection per season, such as Christmas or Easter, that exists only while its dates are on, filled from MDBList lists, tags and named titles.
- Curated shelves: an optional language model sorts titles into seasons and builds a few themed shelves every week, each with a one-sentence blurb.
- Collection covers: every collection vetrina owns gets a 2x2 collage of its members' posters, changed weekly, and a description (the season's `overview` or the shelf's blurb). Collections are created locked, so Jellyfin cannot match them to an unrelated collection.
- Dashboard: a web page with health, recent and upcoming poster changes, seasons, shelves, the run history and a page per title.

## Quick start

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

```toml
timezone = "Europe/Rome"

[jellyfin]
url = "http://jellyfin:8096"
libraries = ["Movies", "Shows"]

[posters]
enabled = true
```

Secrets come only from the environment and are never printed: `VETRINA_JELLYFIN_API_KEY` is required, `VETRINA_MDBLIST_API_KEY` is for season lists, `VETRINA_LLM_API_KEY` is for the curator (optional for a local model server). The image runs as uid 1000, so `./vetrina/state` must belong to uid 1000. Try a module first with `docker exec vetrina /vetrina once posters --dry-run`.

## Commands

```
vetrina [--config <path>] <command>   config: --config, else $VETRINA_CONFIG, else /config/vetrina.toml
  run [--dry-run]              run the scheduler until SIGTERM or SIGINT
  once <job|all> [--dry-run]   run one job now, even if its module is off; `all` runs the enabled scheduled jobs
  jobs                         list the jobs, their schedules and next run times
  check                        validate the config and the connection to Jellyfin
  health                       exit 0 while the daemon's heartbeat is fresh
```

Jobs run one at a time. Manual jobs such as `posters.restore` and `posters.pools` run only through `once`. `VETRINA_LOG` sets the log level, for example `debug` or `info,vetrina::jellyfin=debug`.

## Configuration

The config is TOML; an unknown key is an error that names the key and line. `vetrina.example.toml` shows the keys with their defaults.

| Key | Default | Meaning |
| --- | --- | --- |
| `timezone` | `UTC` | zone for schedules and season dates |
| `state_dir` | `/state` | the only path vetrina writes to |
| `dry_run` | `false` | log every change instead of making it |
| `jellyfin.url`, `jellyfin.libraries` | required | server address and the libraries vetrina may read and change |
| `posters.enabled`, `posters.schedule` | `false`, `30 4 * * *` | poster rotation and its cron schedule |
| `posters.max_per_run`, `posters.cooldown_days` | `25`, `7` | most titles changed per run, days before a title changes again |
| `posters.pool_size` | `8` | candidate posters kept per title |
| `posters.languages` | `["en", ""]` | poster languages, `""` is textless; the first two share the pool three to one |
| `posters.skip_tag` | `vetrina-skip` | titles with this tag are never changed |
| `seasons.enabled`, `seasons.schedule` | `false`, `0 5 * * *` | seasonal collections |
| `[[seasons.season]]` | none | `key`, `name`, `overview`, `window` (`12-01..01-06` or `easter-14..easter+1`), `lists`, `tags`, `include`, `exclude` |
| `curator.enabled`, `curator.base_url`, `curator.model` | `false`, required | the language model curator, on any OpenAI compatible chat completions server |
| `curator.headers` | empty | extra request headers; they may appear in logs, so keys belong in `VETRINA_LLM_API_KEY` |
| `covers.enabled`, `covers.schedule` | `true`, `15 5 * * *` | collection covers and descriptions |
| `web.enabled`, `web.listen` | `false`, `0.0.0.0:8080` | the dashboard |
| `web.actions` | `false` | let the dashboard refresh poster pools |

The curator sends the model only titles, original titles, years, kinds, genres and a short overview; never ids, paths, tags, users or watch data.

## Dashboard

With `web.enabled = true`, `vetrina run` also serves the dashboard on `web.listen`. It is off by default and has no login of its own: put it behind a reverse proxy that authenticates, or do not publish its port, because anyone who reaches it can read everything it shows. Secrets never appear in its answers.

Without `web.actions` it answers only GET and HEAD. With `web.actions = true` it can rebuild the poster pool of one title, or of every title in the background, from Jellyfin's list of remote images. A refresh never changes a poster, never writes to Jellyfin and keeps the rotation state; it does not start while another job runs, and it is recorded in the run history. Actions are accepted only from the dashboard's own page.

## State and undo

- Everything vetrina remembers is JSON in `state_dir`. Before a poster changes for the first time, the original is saved in `posters/originals` (about 1 MB per title), and nothing changes unless that copy is on disk. `vetrina once posters.restore` puts the originals back; disable `posters` first, or the next run starts rotating again. A title missing from the server for 30 days is forgotten with its original.
- A poster or cover changed by hand is left alone from then on. Locked titles are never changed.
- Only the allow-listed libraries are read and changed. The only thing vetrina deletes is a collection the same module created; it never deletes media and leaves alone a collection someone else made. Deleting the state directory makes it forget which collections it owns, and it then refuses to change them.
- `--dry-run` or `dry_run = true` sends no changes at all.

## Development

One Rust package: shared code in `src/`, one directory per module (`src/posters`, `src/seasons`, `src/curator`, `src/web`). A module exposes its `Config` table and `jobs(&Config) -> Vec<JobSpec>`. The checks are `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`.

The end-to-end tests in `tests/e2e*.rs` run only when `VETRINA_E2E_JELLYFIN_URL` and `VETRINA_E2E_JELLYFIN_API_KEY` are set. They create and delete collections and swap posters, so never point them at a server you care about. Merges to `main` are released as `vYYYY.MM.DD` to `ghcr.io/tatoalo/vetrina`.
